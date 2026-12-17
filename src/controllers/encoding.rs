use crate::arguments::{
    remove as strip_argument, value as last_argument_value, values as argument_values,
};
use crate::controllers::video::ClipSettings;
use crate::media::{self, MediaInspection};
use crate::media_values::parse_time as parse_timecode;
use crate::model::{AudioStreamInfo, OutputContainer, SubtitleStreamInfo, VideoFile};
use crate::process::{CancellationToken, ManagedChild, SleepInhibitor, command_without_window};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PREVIEW_DURATION_SECONDS: f64 = 30.0;
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(200);
const FFMPEG_STALL_TIMEOUT: Duration = Duration::from_secs(180);
const TARGET_SIZE_HEADROOM: f64 = 0.96;
const TARGET_SIZE_FIXED_OVERHEAD_BYTES: u64 = 64 * 1_024;
const MINIMUM_VIDEO_BITRATE: u64 = 50_000;

/// Snapshot of the user's settings. Stream indexes are resolved anew for each input.
#[derive(Default)]
pub struct EncodingOptions {
    pub copy_all_audio: bool,
    pub arguments: Vec<String>,
    pub advanced_arguments: Vec<String>,
    pub crop: Option<crate::controllers::crop::CropRect>,
    pub audio_reference: Option<Vec<AudioStreamInfo>>,
    pub subtitle_reference: Option<Vec<SubtitleStreamInfo>>,
}

impl EncodingOptions {
    fn resolve(&self, inspection: &MediaInspection) -> Result<Vec<String>, String> {
        let audio_positions = self
            .audio_reference
            .as_ref()
            .map(|reference| media::resolve_audio_tracks(reference, &inspection.info.audio_streams))
            .transpose()?;
        let subtitle_positions = self
            .subtitle_reference
            .as_ref()
            .map(|reference| {
                media::resolve_subtitle_tracks(reference, &inspection.info.subtitle_streams)
            })
            .transpose()?;
        let mut arguments = self.arguments.clone();
        for index in 0..arguments.len().saturating_sub(1) {
            if arguments[index] != "-map" {
                continue;
            }
            let value = &arguments[index + 1];
            if let Some(positions) = &audio_positions
                && let Some(position) = value
                    .strip_prefix("0:a:")
                    .and_then(|value| value.trim_end_matches('?').parse::<usize>().ok())
            {
                let actual = positions
                    .get(position)
                    .ok_or("Invalid selected audio track.")?;
                arguments[index + 1] = format!("0:a:{actual}");
            } else if let (Some(reference), Some(positions)) =
                (&self.subtitle_reference, &subtitle_positions)
                && let Some(stream_index) = value
                    .strip_prefix("0:")
                    .and_then(|value| value.trim_end_matches('?').parse::<usize>().ok())
                && let Some(position) = reference
                    .iter()
                    .position(|stream| stream.index == stream_index)
            {
                arguments[index + 1] = format!(
                    "0:{}",
                    inspection.info.subtitle_streams[positions[position]].index
                );
            }
        }
        // UI track selection uses subtractive mappings and requires an initial map.
        if arguments
            .windows(2)
            .find(|pair| pair[0] == "-map")
            .is_some_and(|pair| pair[1].starts_with('-'))
        {
            arguments.splice(0..0, ["-map".to_owned(), "0".to_owned()]);
        }
        arguments.extend(self.advanced_arguments.iter().cloned());
        crate::arguments::merge_svt_params(&mut arguments);
        Ok(apply_output_metadata_policy(arguments))
    }
}

const STALE_TRACK_STATISTIC_TAGS: &[&str] = &[
    "BPS",
    "BPS-eng",
    "NUMBER_OF_FRAMES",
    "NUMBER_OF_FRAMES-eng",
    "NUMBER_OF_BYTES",
    "NUMBER_OF_BYTES-eng",
    "_STATISTICS_WRITING_APP",
    "_STATISTICS_WRITING_DATE_UTC",
    "_STATISTICS_TAGS",
    "DURATION",
    "DURATION-eng",
];

/// Preserve descriptive metadata while preventing source track statistics from
/// being attached to newly encoded streams. FFmpeg's Matroska muxer writes fresh
/// duration tags; statistics that require a second full-file analysis are omitted
/// instead of publishing values copied from the input.
fn apply_output_metadata_policy(mut arguments: Vec<String>) -> Vec<String> {
    for tag in STALE_TRACK_STATISTIC_TAGS {
        arguments.push("-metadata:s".to_owned());
        arguments.push(format!("{tag}="));
    }
    arguments
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodingKind {
    Preview,
    Batch,
}

impl EncodingKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preview => "Preview encode",
            Self::Batch => "Batch encode",
        }
    }
}

#[derive(Clone, Debug)]
pub struct EncodingProgress {
    pub kind: EncodingKind,
    pub current_file_name: String,
    pub current_file_index: usize,
    pub total_files: usize,
    pub file_progress: f32,
    pub overall_progress: f32,
    pub encoded_seconds: f64,
    pub duration_seconds: Option<f64>,
    pub file_started_at: Instant,
    pub average_fps: Option<f64>,
    pub phase: String,
}

#[derive(Default)]
pub struct EncodingController {
    progress: Option<EncodingProgress>,
    update_receiver: Option<Receiver<EncodingUpdate>>,
    cancellation: CancellationToken,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone)]
struct EncodeJob {
    input_path: PathBuf,
    file_name: String,
    output_path: PathBuf,
    container: OutputContainer,
    start_seconds: Option<f64>,
    duration_seconds: Option<f64>,
    target_duration_seconds: Option<f64>,
}

enum EncodingUpdate {
    FileStarted {
        file_name: String,
        file_index: usize,
        total_files: usize,
    },
    FileProgress {
        file_progress: f32,
        overall_progress: f32,
        encoded_seconds: f64,
        duration_seconds: Option<f64>,
    },
    AverageFps(f64),
    Phase(String),
    Completed {
        kind: EncodingKind,
        total_files: usize,
    },
    Failed(String),
    Cancelled,
}

impl EncodingController {
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn is_cancelling(&self) -> bool {
        self.is_running() && self.cancellation.is_cancelled()
    }
    pub fn is_running(&self) -> bool {
        self.progress.is_some()
    }

    pub fn progress(&self) -> Option<&EncodingProgress> {
        self.progress.as_ref()
    }

    pub fn start_preview(
        &mut self,
        input_path: PathBuf,
        file_name: String,
        duration_seconds: f64,
        output_directory: PathBuf,
        container: OutputContainer,
        options: EncodingOptions,
        target_size_megabytes: Option<f64>,
        clip_settings: Option<ClipSettings>,
    ) -> Result<(), String> {
        if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
            return Err(
                "The selected file does not have a usable duration for a preview encode."
                    .to_owned(),
            );
        }

        let (clip_start, clip_duration) = effective_clip_window(
            duration_seconds,
            clip_settings.map(|clip| clip.start_seconds),
            clip_settings.map(|clip| clip.duration_seconds),
        )?;
        let preview_duration = clip_duration.min(PREVIEW_DURATION_SECONDS);
        let preview_start = clip_start + ((clip_duration - preview_duration) / 2.0).max(0.0);
        let output_path = available_output_path(preview_output_path(
            &output_directory,
            &input_path,
            container.extension(),
        ));
        self.start(
            EncodingKind::Preview,
            vec![EncodeJob {
                input_path,
                file_name,
                output_path,
                container,
                start_seconds: Some(preview_start),
                duration_seconds: Some(preview_duration),
                target_duration_seconds: Some(clip_duration),
            }],
            options,
            target_size_megabytes,
        )
    }

    pub fn start_batch(
        &mut self,
        video_files: Vec<VideoFile>,
        output_directory: PathBuf,
        container: OutputContainer,
        options: EncodingOptions,
        target_size_megabytes: Option<f64>,
        clip_settings: Option<ClipSettings>,
    ) -> Result<(), String> {
        if video_files.is_empty() {
            return Err("There are no video files to encode.".to_owned());
        }

        let jobs = video_files
            .into_iter()
            .map(|file| EncodeJob {
                output_path: available_output_path(batch_output_path(
                    &output_directory,
                    &file.path,
                    container.extension(),
                )),
                input_path: file.path,
                file_name: file.name,
                container,
                start_seconds: clip_settings.map(|clip| clip.start_seconds),
                duration_seconds: clip_settings.map(|clip| clip.duration_seconds),
                target_duration_seconds: None,
            })
            .collect();
        self.start(EncodingKind::Batch, jobs, options, target_size_megabytes)
    }

    pub fn poll(&mut self) -> Option<String> {
        loop {
            let update = match &self.update_receiver {
                Some(receiver) => receiver.try_recv(),
                None => return None,
            };

            match update {
                Ok(EncodingUpdate::FileStarted {
                    file_name,
                    file_index,
                    total_files,
                }) => {
                    if let Some(progress) = &mut self.progress {
                        progress.current_file_name = file_name;
                        progress.current_file_index = file_index;
                        progress.total_files = total_files;
                        progress.file_progress = 0.0;
                        progress.overall_progress = file_index as f32 / total_files as f32;
                        progress.encoded_seconds = 0.0;
                        progress.duration_seconds = None;
                        progress.file_started_at = Instant::now();
                        progress.average_fps = None;
                        progress.phase = "Preparing encode".to_owned();
                    }
                }
                Ok(EncodingUpdate::FileProgress {
                    file_progress,
                    overall_progress,
                    encoded_seconds,
                    duration_seconds,
                }) => {
                    if let Some(progress) = &mut self.progress {
                        progress.file_progress = file_progress;
                        progress.overall_progress = overall_progress;
                        progress.encoded_seconds = encoded_seconds;
                        progress.duration_seconds = duration_seconds;
                    }
                }
                Ok(EncodingUpdate::AverageFps(average_fps)) => {
                    if let Some(progress) = &mut self.progress {
                        progress.average_fps = Some(average_fps);
                    }
                }
                Ok(EncodingUpdate::Phase(phase)) => {
                    if let Some(progress) = &mut self.progress {
                        progress.phase = phase;
                    }
                }
                Ok(EncodingUpdate::Completed { kind, total_files }) => {
                    self.progress = None;
                    self.update_receiver = None;
                    return Some(match kind {
                        EncodingKind::Preview => "Preview encode completed.".to_owned(),
                        EncodingKind::Batch => format!("Completed encoding {total_files} file(s)."),
                    });
                }
                Ok(EncodingUpdate::Cancelled) => {
                    self.progress = None;
                    self.update_receiver = None;
                    return Some("Encoding cancelled. Completed files are kept; an unfinished output may remain.".to_owned());
                }
                Ok(EncodingUpdate::Failed(error)) => {
                    self.progress = None;
                    self.update_receiver = None;
                    return Some(error);
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.progress = None;
                    self.update_receiver = None;
                    return Some("The encoding task ended unexpectedly.".to_owned());
                }
            }
        }
    }

    fn start(
        &mut self,
        kind: EncodingKind,
        jobs: Vec<EncodeJob>,
        options: EncodingOptions,
        target_size_megabytes: Option<f64>,
    ) -> Result<(), String> {
        if self.is_running() {
            return Err("An encode is already in progress.".to_owned());
        }
        self.cancellation = CancellationToken::default();
        let cancel = self.cancellation.clone();
        let target_size_bytes = target_size_megabytes.map(target_size_bytes).transpose()?;
        let first_job = jobs
            .first()
            .ok_or_else(|| "There are no video files to encode.".to_owned())?;
        let total_files = jobs.len();
        let (sender, receiver) = mpsc::channel();
        self.progress = Some(EncodingProgress {
            kind,
            current_file_name: first_job.file_name.clone(),
            current_file_index: 0,
            total_files,
            file_progress: 0.0,
            overall_progress: 0.0,
            encoded_seconds: 0.0,
            duration_seconds: None,
            file_started_at: Instant::now(),
            average_fps: None,
            phase: "Preparing encode".to_owned(),
        });
        self.update_receiver = Some(receiver);

        self.worker = Some(thread::spawn(move || {
            let _sleep_inhibitor = SleepInhibitor::acquire();
            for (index, job) in jobs.iter().enumerate() {
                if cancel.is_cancelled() {
                    let _ = sender.send(EncodingUpdate::Cancelled);
                    return;
                }
                if sender
                    .send(EncodingUpdate::FileStarted {
                        file_name: job.file_name.clone(),
                        file_index: index,
                        total_files,
                    })
                    .is_err()
                {
                    return;
                }

                if let Err(error) = encode_job(
                    job,
                    &options,
                    target_size_bytes,
                    &cancel,
                    index,
                    total_files,
                    &sender,
                ) {
                    let update = if cancel.is_cancelled() {
                        EncodingUpdate::Cancelled
                    } else {
                        EncodingUpdate::Failed(error)
                    };
                    let _ = sender.send(update);
                    return;
                }
            }

            let update = if cancel.is_cancelled() {
                EncodingUpdate::Cancelled
            } else {
                EncodingUpdate::Completed { kind, total_files }
            };
            let _ = sender.send(update);
        }));
        Ok(())
    }
}

fn encode_job(
    job: &EncodeJob,
    options: &EncodingOptions,
    target_size_bytes: Option<u64>,
    cancel: &CancellationToken,
    file_index: usize,
    total_files: usize,
    sender: &mpsc::Sender<EncodingUpdate>,
) -> Result<(), String> {
    cancel.check().map_err(|error| error.to_string())?;
    let output_directory = job.output_path.parent().ok_or_else(|| {
        format!(
            "Could not determine the output folder for {}.",
            job.file_name
        )
    })?;
    fs::create_dir_all(output_directory).map_err(|error| {
        format!(
            "Could not create output folder {}: {error}",
            output_directory.display()
        )
    })?;
    let _ = sender.send(EncodingUpdate::Phase(
        "Checking input and output access".to_owned(),
    ));
    verify_job_access(job, output_directory)?;

    let _ = sender.send(EncodingUpdate::Phase("Reading source metadata".to_owned()));
    let inspection = if target_size_bytes.is_some() {
        media::inspect_with_bitrates(&job.input_path, cancel)?
    } else {
        media::inspect_cancellable(&job.input_path, cancel)?
    };
    let mut resolved_arguments = options
        .resolve(&inspection)
        .map_err(|error| format!("{}: {error}", job.file_name))?;
    crate::controllers::audio::enforce_audio_policy(
        &mut resolved_arguments,
        job.container,
        options.copy_all_audio,
    );
    if let Some(crop) = options.crop {
        let dimensions = inspection.info.video_dimensions.ok_or_else(|| {
            format!(
                "{}: The video has no usable dimensions for cropping.",
                job.file_name
            )
        })?;
        crop.validate(dimensions.width, dimensions.height)
            .map_err(|error| format!("{}: {error}", job.file_name))?;
        resolved_arguments =
            crate::controllers::crop::apply_crop_filter(resolved_arguments, Some(crop));
    }
    let ffmpeg_args = resolved_arguments.as_slice();
    let windowed = job.start_seconds.is_some() || job.duration_seconds.is_some();
    let mut effective_job = job.clone();
    let expected_duration = if windowed {
        if let Some(source_duration) = inspection.info.duration_seconds {
            let (start_seconds, duration_seconds) =
                effective_clip_window(source_duration, job.start_seconds, job.duration_seconds)?;
            effective_job.start_seconds = Some(start_seconds);
            effective_job.duration_seconds = Some(duration_seconds);
            Some(duration_seconds)
        } else {
            job.duration_seconds
        }
    } else {
        inspection.info.duration_seconds
    };
    let expected_frames = windowed
        .then_some(expected_duration)
        .flatten()
        .and_then(|duration| {
            inspection
                .info
                .video_frame_rate
                .map(|frame_rate| (duration * frame_rate).round() as u64)
        })
        .or(inspection.total_frames)
        .filter(|frames| *frames > 0);
    if sender
        .send(EncodingUpdate::FileProgress {
            file_progress: 0.0,
            overall_progress: file_index as f32 / total_files as f32,
            encoded_seconds: 0.0,
            duration_seconds: expected_duration,
        })
        .is_err()
    {
        return Ok(());
    }

    if target_size_bytes.is_some() {
        let _ = sender.send(EncodingUpdate::Phase(
            "Calculating target-size stream budget".to_owned(),
        ));
    }
    let target_plan = target_size_bytes
        .map(|target_bytes| {
            let duration = job
                .target_duration_seconds
                .or(expected_duration)
                .ok_or_else(|| {
                    format!(
                        "Target-size mode needs a usable output duration for {}.",
                        job.file_name
                    )
                })?;
            build_target_size_plan(
                &inspection.info.audio_streams,
                ffmpeg_args,
                target_bytes,
                duration,
            )
        })
        .transpose()?;
    let mut job_arguments = target_plan
        .as_ref()
        .map(|plan| plan.arguments.clone())
        .unwrap_or_else(|| ffmpeg_args.to_vec());
    sanitize_container_subtitles(
        &mut job_arguments,
        &inspection.info.subtitle_streams,
        job.container,
    );
    // A cover can have no packets after a seek. Mapping it into a video encoder
    // holds up the muxer header and FFmpeg's progress reports until EOF.
    // Use video ordinals so the exclusions survive the video-only analysis pass.
    if job_arguments.iter().any(|arg| arg == "-map")
        && last_argument_value(&job_arguments, "-c:v") != Some("copy")
    {
        for ordinal in &inspection.attached_pictures {
            job_arguments.extend(["-map".to_owned(), format!("-0:v:{ordinal}?")]);
        }
    }
    if windowed {
        // Source chapter endpoints can extend Matroska/WebM's reported container
        // duration beyond a clipped stream. Rebuilding partial chapter tables is
        // ambiguous, so clipped outputs intentionally omit inherited chapters.
        strip_argument(&mut job_arguments, "-map_chapters");
        job_arguments.extend(["-map_chapters".to_owned(), "-1".to_owned()]);
    }
    let two_pass = target_plan.as_ref().is_some_and(|plan| plan.two_pass);
    let pass_logs = two_pass.then(|| PassLogFiles::new(file_index));

    if let (Some(plan), Some(pass_logs)) = (&target_plan, &pass_logs) {
        let _ = sender.send(EncodingUpdate::Phase(format!(
            "Target-size analysis pass (video {} kbps, audio budget {} kbps)",
            plan.video_bitrate / 1_000,
            plan.audio_bitrate / 1_000
        )));
        let mut analysis_arguments = job_arguments.clone();
        if plan.video_first_mapping {
            retain_video_only_mapping(&mut analysis_arguments);
        }
        append_pass_arguments(&mut analysis_arguments, 1, pass_logs.prefix());
        let progress_file = ProgressFile::new(file_index);
        let mut command = monitored_ffmpeg_command(progress_file.path(), true);
        append_input_arguments(&mut command, &effective_job);
        command.args(&analysis_arguments);
        append_output_duration(&mut command, &effective_job);
        command
            .args(["-an", "-sn", "-dn", "-f", "null"])
            .arg(null_output_path());
        run_monitored_command(
            command,
            progress_file.path(),
            &effective_job,
            expected_duration,
            expected_frames,
            0.0,
            0.45,
            file_index,
            total_files,
            sender,
            cancel,
        )?;
    }

    if let Some(plan) = &target_plan {
        let pass_label = if two_pass {
            "Target-size encode pass (2 of 2)"
        } else {
            "Target-size VBR encode"
        };
        let _ = sender.send(EncodingUpdate::Phase(format!(
            "{pass_label} — video {} kbps, audio budget {} kbps",
            plan.video_bitrate / 1_000,
            plan.audio_bitrate / 1_000
        )));
    } else {
        let _ = sender.send(EncodingUpdate::Phase("Encoding".to_owned()));
    }
    if let Some(pass_logs) = &pass_logs {
        append_pass_arguments(&mut job_arguments, 2, pass_logs.prefix());
    }
    apply_container_compatibility_arguments(&mut job_arguments, job.container);
    let progress_file = ProgressFile::new(file_index);
    let mut command = monitored_ffmpeg_command(progress_file.path(), false);
    append_input_arguments(&mut command, &effective_job);
    command.args(&job_arguments);
    append_output_duration(&mut command, &effective_job);
    command.arg(&job.output_path);
    let (stage_start, stage_span) = if two_pass { (0.45, 0.55) } else { (0.0, 1.0) };
    run_monitored_command(
        command,
        progress_file.path(),
        &effective_job,
        expected_duration,
        expected_frames,
        stage_start,
        stage_span,
        file_index,
        total_files,
        sender,
        cancel,
    )?;

    if windowed {
        let _ = sender.send(EncodingUpdate::Phase(
            "Validating clipped output metadata".to_owned(),
        ));
        media::validate_clipped_output(
            &job.output_path,
            expected_duration.ok_or_else(|| {
                format!(
                    "Could not validate the clip duration for {}.",
                    job.file_name
                )
            })?,
            cancel,
        )?;
    }

    let _ = sender.send(EncodingUpdate::FileProgress {
        file_progress: 1.0,
        overall_progress: (file_index + 1) as f32 / total_files as f32,
        encoded_seconds: expected_duration.unwrap_or_default(),
        duration_seconds: expected_duration,
    });
    cancel.check().map_err(|error| error.to_string())?;
    Ok(())
}

fn monitored_ffmpeg_command(progress_path: &Path, overwrite: bool) -> Command {
    let mut command = ffmpeg_command();
    command
        .args(["-hide_banner", "-nostdin"])
        .arg(if overwrite { "-y" } else { "-n" })
        .args(["-stats_period", "0.25", "-progress"])
        .arg(progress_path)
        .args(["-nostats", "-loglevel", "error"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn verify_job_access(job: &EncodeJob, output_directory: &Path) -> Result<(), String> {
    let mut input = fs::File::open(&job.input_path)
        .map_err(|error| format!("Could not open input {}: {error}", job.input_path.display()))?;
    let mut first_byte = [0_u8; 1];
    input
        .read_exact(&mut first_byte)
        .map_err(|error| format!("Could not read input {}: {error}", job.input_path.display()))?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let test_path = output_directory.join(format!(
        ".bffmpeg-write-test-{}-{nonce}.tmp",
        std::process::id()
    ));
    let write_result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&test_path)
        .and_then(|mut file| file.write_all(b"BFFmpeg output access test"));
    let _ = fs::remove_file(&test_path);
    write_result.map_err(|error| {
        format!(
            "Could not write to output folder {}: {error}",
            output_directory.display()
        )
    })
}

fn append_input_arguments(command: &mut Command, job: &EncodeJob) {
    if let Some(start_seconds) = job.start_seconds {
        command.args(["-ss", &format_seconds(start_seconds)]);
    }
    command.arg("-i").arg(&job.input_path);
    if job.start_seconds.is_some_and(|start| start > 0.0) {
        command.args(["-ss", "0"]);
    }
}

fn append_output_duration(command: &mut Command, job: &EncodeJob) {
    if let Some(duration_seconds) = job.duration_seconds {
        command.args(["-t", &format_seconds(duration_seconds)]);
    }
    if job.start_seconds.is_some_and(|start| start > 0.0) {
        command.args(["-avoid_negative_ts", "make_zero"]);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_monitored_command(
    mut command: Command,
    progress_path: &Path,
    job: &EncodeJob,
    expected_duration: Option<f64>,
    expected_frames: Option<u64>,
    stage_start: f32,
    stage_span: f32,
    file_index: usize,
    total_files: usize,
    sender: &mpsc::Sender<EncodingUpdate>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    cancel.check().map_err(|error| error.to_string())?;
    let mut child = ManagedChild(command.spawn().map_err(|error| {
        format!(
            "Could not start ffmpeg for {}. Ensure FFmpeg is installed and in PATH. ({error})",
            job.file_name
        )
    })?);
    let stderr = child
        .0
        .stderr
        .take()
        .ok_or_else(|| "Could not read ffmpeg error output.".to_owned())?;
    let stderr_reader = thread::spawn(move || {
        let mut stderr = stderr;
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let mut progress_offset = 0_u64;
    let mut pending_progress = Vec::new();
    let mut last_stage_progress = 0.0_f32;
    let last_progress_at = std::cell::Cell::new(Instant::now());
    let mut report_progress = |line: &str| {
        last_progress_at.set(Instant::now());
        if let Some(average_fps) = parse_progress_fps(line) {
            let _ = sender.send(EncodingUpdate::AverageFps(average_fps));
        }
        let Some((file_progress, encoded_seconds)) =
            progress_position(line, expected_duration, expected_frames)
        else {
            return;
        };
        if file_progress <= last_stage_progress + f32::EPSILON {
            return;
        }
        last_stage_progress = file_progress;
        let file_progress = stage_start + file_progress * stage_span;
        let overall_progress = (file_index as f32 + file_progress) / total_files as f32;
        let _ = sender.send(EncodingUpdate::FileProgress {
            file_progress,
            overall_progress,
            encoded_seconds,
            duration_seconds: expected_duration,
        });
    };

    let status = loop {
        if cancel.is_cancelled() {
            drop(child);
            let _ = stderr_reader.join();
            return Err("Encoding cancelled.".to_owned());
        }
        read_new_progress_records(
            progress_path,
            &mut progress_offset,
            &mut pending_progress,
            &mut report_progress,
        )
        .map_err(|error| {
            format!(
                "Could not read ffmpeg progress for {}: {error}",
                job.file_name
            )
        })?;
        match child
            .0
            .try_wait()
            .map_err(|error| format!("Could not monitor ffmpeg for {}: {error}", job.file_name))?
        {
            Some(status) => break status,
            None => {
                if last_progress_at.get().elapsed() >= FFMPEG_STALL_TIMEOUT {
                    let _ = child.0.kill();
                    let _ = child.0.wait();
                    let detail = stderr_reader.join().unwrap_or_default();
                    let detail = detail.trim();
                    return Err(if detail.is_empty() {
                        format!(
                            "FFmpeg produced no progress for {} seconds while encoding {}. Check network connectivity and source/output permissions.",
                            FFMPEG_STALL_TIMEOUT.as_secs(),
                            job.file_name
                        )
                    } else {
                        format!("FFmpeg stalled while encoding {}: {detail}", job.file_name)
                    });
                }
                thread::sleep(PROGRESS_POLL_INTERVAL)
            }
        }
    };
    read_new_progress_records(
        progress_path,
        &mut progress_offset,
        &mut pending_progress,
        &mut report_progress,
    )
    .map_err(|error| {
        format!(
            "Could not read final ffmpeg progress for {}: {error}",
            job.file_name
        )
    })?;
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("ffmpeg failed while encoding {}.", job.file_name)
        } else {
            format!("ffmpeg failed while encoding {}: {detail}", job.file_name)
        });
    }

    let completed_progress = stage_start + stage_span;
    let _ = sender.send(EncodingUpdate::FileProgress {
        file_progress: completed_progress,
        overall_progress: (file_index as f32 + completed_progress) / total_files as f32,
        encoded_seconds: expected_duration.unwrap_or_default(),
        duration_seconds: expected_duration,
    });
    Ok(())
}

struct TargetSizePlan {
    arguments: Vec<String>,
    video_bitrate: u64,
    audio_bitrate: u64,
    two_pass: bool,
    video_first_mapping: bool,
}

fn effective_clip_window(
    source_duration: f64,
    start_seconds: Option<f64>,
    duration_seconds: Option<f64>,
) -> Result<(f64, f64), String> {
    let start_seconds = start_seconds.unwrap_or(0.0);
    if !source_duration.is_finite() || source_duration <= 0.0 {
        return Err("The source does not have a usable duration.".to_owned());
    }
    if !start_seconds.is_finite() || start_seconds < 0.0 || start_seconds >= source_duration {
        return Err(format!(
            "Clip start {} is outside a source that is {} long.",
            format_seconds(start_seconds),
            format_seconds(source_duration)
        ));
    }
    let available_duration = source_duration - start_seconds;
    let duration_seconds = duration_seconds.unwrap_or(available_duration);
    if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return Err("Clip duration must be greater than zero.".to_owned());
    }
    Ok((start_seconds, duration_seconds.min(available_duration)))
}

fn target_size_bytes(megabytes: f64) -> Result<u64, String> {
    if !megabytes.is_finite() || megabytes < 0.5 {
        return Err("Target size must be at least 0.5 MB.".to_owned());
    }
    let bytes = megabytes * 1_000_000.0;
    if bytes > u64::MAX as f64 {
        return Err("Target size is too large.".to_owned());
    }
    Ok(bytes.round() as u64)
}

fn build_target_size_plan(
    audio_streams: &[AudioStreamInfo],
    ffmpeg_args: &[String],
    target_bytes: u64,
    duration_seconds: f64,
) -> Result<TargetSizePlan, String> {
    if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return Err("Target-size mode needs a usable source duration.".to_owned());
    }

    let audio_bitrate = estimated_output_audio_bitrate(audio_streams, ffmpeg_args);
    let video_bitrate =
        calculate_target_video_bitrate(target_bytes, duration_seconds, audio_bitrate)?;
    let encoder = last_argument_value(ffmpeg_args, "-c:v").unwrap_or_default();
    let two_pass = matches!(encoder, "libx264" | "libx265" | "libsvtav1" | "libaom-av1");
    let mut arguments = ffmpeg_args.to_vec();
    let video_first_mapping = two_pass && normalize_two_pass_stream_mapping(&mut arguments);
    strip_video_rate_control_arguments(&mut arguments);
    arguments.push("-b:v".to_owned());
    arguments.push(video_bitrate.to_string());

    if matches!(encoder, "hevc_nvenc" | "h264_nvenc" | "av1_nvenc") {
        strip_argument(&mut arguments, "-rc");
        arguments.extend(["-rc".to_owned(), "vbr".to_owned()]);
        arguments.extend([
            "-maxrate".to_owned(),
            video_bitrate.saturating_mul(3).div_ceil(2).to_string(),
            "-bufsize".to_owned(),
            video_bitrate.saturating_mul(3).to_string(),
        ]);
    }

    Ok(TargetSizePlan {
        arguments,
        video_bitrate,
        audio_bitrate,
        two_pass,
        video_first_mapping,
    })
}

fn calculate_target_video_bitrate(
    target_bytes: u64,
    duration_seconds: f64,
    audio_bitrate: u64,
) -> Result<u64, String> {
    let usable_bytes =
        (target_bytes as f64 * TARGET_SIZE_HEADROOM) - TARGET_SIZE_FIXED_OVERHEAD_BYTES as f64;
    let total_bitrate = if usable_bytes > 0.0 {
        ((usable_bytes * 8.0) / duration_seconds).floor() as u64
    } else {
        0
    };
    if total_bitrate <= audio_bitrate.saturating_add(MINIMUM_VIDEO_BITRATE) {
        let minimum_bytes = (((audio_bitrate + MINIMUM_VIDEO_BITRATE) as f64 * duration_seconds)
            / 8.0
            + TARGET_SIZE_FIXED_OVERHEAD_BYTES as f64)
            / TARGET_SIZE_HEADROOM;
        return Err(format!(
            "The target is too small for this file's duration and audio. Use at least {:.2} MB or lower/exclude audio tracks.",
            minimum_bytes / 1_000_000.0
        ));
    }

    Ok(total_bitrate - audio_bitrate)
}

fn estimated_output_audio_bitrate(input_streams: &[AudioStreamInfo], arguments: &[String]) -> u64 {
    if arguments.iter().any(|argument| argument == "-an") {
        return 0;
    }
    selected_audio_streams(input_streams, arguments)
        .into_iter()
        .enumerate()
        .map(|(output_index, stream)| {
            let scoped_codec = format!("-c:a:{output_index}");
            let codec = last_argument_value(arguments, &scoped_codec)
                .or_else(|| last_argument_value(arguments, "-c:a"))
                .unwrap_or("copy");
            let scoped_bitrate = format!("-b:a:{output_index}");
            last_argument_value(arguments, &scoped_bitrate)
                .or_else(|| last_argument_value(arguments, "-b:a"))
                .and_then(parse_ffmpeg_bitrate)
                .unwrap_or_else(|| default_audio_bitrate(codec, stream))
        })
        .sum()
}

fn selected_audio_streams<'a>(
    input_streams: &'a [AudioStreamInfo],
    arguments: &[String],
) -> Vec<&'a AudioStreamInfo> {
    let maps = argument_values(arguments, "-map");
    if maps.ends_with(&["-0:a?", "0:a?"]) {
        return input_streams.iter().collect();
    }
    let removes_all_audio = maps
        .iter()
        .any(|map| matches!(map.trim_end_matches('?'), "-0:a" | "-0:a:0" | "-0:a:m"));
    let explicit_audio_indexes = maps
        .iter()
        .filter(|map| !map.starts_with('-'))
        .filter_map(|map| {
            map.trim_end_matches('?')
                .strip_prefix("0:a:")?
                .parse::<usize>()
                .ok()
        })
        .collect::<Vec<_>>();

    if removes_all_audio || !explicit_audio_indexes.is_empty() {
        return explicit_audio_indexes
            .into_iter()
            .filter_map(|index| input_streams.get(index))
            .collect();
    }
    if maps.is_empty() {
        return input_streams.first().into_iter().collect();
    }
    if maps
        .iter()
        .any(|map| matches!(map.trim_end_matches('?'), "0" | "0:a" | "0:a:m" | "0:a:0"))
    {
        return input_streams.iter().collect();
    }
    Vec::new()
}

fn default_audio_bitrate(codec: &str, stream: &AudioStreamInfo) -> u64 {
    match codec {
        "copy" => stream.bitrate.unwrap_or(256_000),
        "libopus" | "opus" => 96_000,
        "aac" => 128_000,
        "ac3" => 448_000,
        "eac3" => 640_000,
        "flac" => stream.channels.unwrap_or(2) as u64 * 400_000,
        codec if codec.starts_with("pcm_") => stream.channels.unwrap_or(2) as u64 * 768_000,
        _ => stream.bitrate.unwrap_or(256_000),
    }
}

fn parse_ffmpeg_bitrate(value: &str) -> Option<u64> {
    let (number, multiplier) = match value.chars().last()? {
        'k' | 'K' => (&value[..value.len() - 1], 1_000.0),
        'm' | 'M' => (&value[..value.len() - 1], 1_000_000.0),
        _ => (value, 1.0),
    };
    let bitrate = number.parse::<f64>().ok()? * multiplier;
    (bitrate.is_finite() && bitrate > 0.0).then_some(bitrate.round() as u64)
}

fn normalize_two_pass_stream_mapping(arguments: &mut Vec<String>) -> bool {
    // Expand the initial all-streams map in video-first order. Subsequent
    // inclusions and exclusions refer to the input and must stay in order.
    let Some(index) = arguments.iter().position(|arg| arg == "-map") else {
        return false;
    };
    if arguments
        .get(index + 1)
        .is_none_or(|map| map.trim_end_matches('?') != "0")
    {
        return false;
    }
    arguments.splice(
        index..index + 2,
        ["v", "a", "s", "t", "d"]
            .into_iter()
            .flat_map(|kind| ["-map".to_owned(), format!("0:{kind}?")]),
    );
    true
}

fn retain_video_only_mapping(arguments: &mut Vec<String>) {
    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "-map"
            && arguments
                .get(index + 1)
                .is_some_and(|map| !map.trim_start_matches('-').starts_with("0:v"))
        {
            arguments.drain(index..(index + 2).min(arguments.len()));
        } else {
            index += 1;
        }
    }
}

fn strip_video_rate_control_arguments(arguments: &mut Vec<String>) {
    for option in [
        "-crf",
        "-cq",
        "-qp",
        "-q:v",
        "-qscale:v",
        "-b:v",
        "-minrate",
        "-maxrate",
        "-bufsize",
        "-pass",
        "-passlogfile",
    ] {
        strip_argument(arguments, option);
    }
}

fn append_pass_arguments(arguments: &mut Vec<String>, pass: u8, passlog_prefix: &Path) {
    strip_argument(arguments, "-pass");
    strip_argument(arguments, "-passlogfile");
    arguments.extend(["-pass".to_owned(), pass.to_string()]);
    arguments.push("-passlogfile".to_owned());
    arguments.push(passlog_prefix.display().to_string());
}

#[cfg(target_os = "windows")]
fn null_output_path() -> &'static str {
    "NUL"
}

#[cfg(not(target_os = "windows"))]
fn null_output_path() -> &'static str {
    "/dev/null"
}

fn apply_container_compatibility_arguments(
    arguments: &mut Vec<String>,
    container: OutputContainer,
) {
    let explicitly_maps_data = argument_values(arguments, "-map").iter().any(|map| {
        map.trim_start_matches('-')
            .trim_end_matches('?')
            .starts_with("0:d")
    });
    if !explicitly_maps_data && !arguments.iter().any(|arg| arg == "-dn") {
        arguments.push("-dn".to_owned());
    }
    if container == OutputContainer::Mp4 {
        let encoder = last_argument_value(arguments, "-c:v").unwrap_or_default();
        if matches!(encoder, "libx265" | "hevc_nvenc")
            && !arguments
                .iter()
                .any(|arg| matches!(arg.as_str(), "-tag:v" | "-vtag"))
        {
            arguments.extend(["-tag:v".to_owned(), "hvc1".to_owned()]);
        }
        if !arguments.iter().any(|arg| arg == "-movflags") {
            arguments.extend(["-movflags".to_owned(), "+faststart".to_owned()]);
        }
    }
}

fn sanitize_container_subtitles(
    arguments: &mut Vec<String>,
    subtitles: &[SubtitleStreamInfo],
    container: OutputContainer,
) {
    if arguments.iter().any(|argument| argument == "-sn") {
        return;
    }
    if container != OutputContainer::Mkv {
        // Text codecs must match the muxer, including scoped preset overrides.
        let default_codec = container.default_subtitle_codec();
        for index in 0..arguments.len().saturating_sub(1) {
            if arguments[index] == "-c:s" || arguments[index].starts_with("-c:s:") {
                arguments[index + 1] = default_codec.to_owned();
            }
        }
        if !arguments.iter().any(|argument| argument == "-c:s") {
            arguments.extend(["-c:s".to_owned(), default_codec.to_owned()]);
        }
        for sub in subtitles.iter().filter(|sub| sub.is_bitmap()) {
            if !arguments.iter().any(|argument| argument == "-map") {
                arguments.extend(["-map".to_owned(), "0".to_owned()]);
            }
            arguments.extend(["-map".to_owned(), format!("-0:{}?", sub.index)]);
        }
    } else {
        // Matroska can retain bitmap tracks, but FFmpeg cannot transcode them to text.
        // Determine their output subtitle ordinal after positive/negative mappings.
        let maps = argument_values(arguments, "-map");
        let mut selected: Vec<usize> = Vec::new();
        for map in maps {
            let map = map.trim_end_matches('?');
            let (negative, selector) = map
                .strip_prefix('-')
                .map_or((false, map), |value| (true, value));
            let matches: Vec<usize> = subtitles
                .iter()
                .enumerate()
                .filter_map(|(ordinal, stream)| {
                    let matched = matches!(selector, "0" | "0:s")
                        || selector == format!("0:{}", stream.index)
                        || selector == format!("0:s:{ordinal}");
                    matched.then_some(ordinal)
                })
                .collect();
            if negative {
                selected.retain(|ordinal| !matches.contains(ordinal));
            } else {
                selected.extend(matches);
            }
        }
        for (output_index, source_index) in selected.into_iter().enumerate() {
            if subtitles[source_index].is_bitmap() {
                arguments.extend([format!("-c:s:{output_index}"), "copy".to_owned()]);
            }
        }
    }
}

fn ffmpeg_command() -> Command {
    command_without_window("ffmpeg")
}

fn batch_output_path(output_directory: &Path, input_path: &Path, extension: &str) -> PathBuf {
    output_directory.join(format!("{}.{}", file_stem(input_path), extension))
}

fn preview_output_path(output_directory: &Path, input_path: &Path, extension: &str) -> PathBuf {
    output_directory.join(format!("{}_preview.{}", file_stem(input_path), extension))
}

fn available_output_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }

    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = file_stem(&path);
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("mkv");
    for index in 1_u32.. {
        let candidate = parent.join(format!("{stem}_{index}.{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("a u32 output suffix should always be available")
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("encode")
        .to_owned()
}

fn format_seconds(seconds: f64) -> String {
    format!("{seconds:.3}")
}

fn parse_progress_seconds(line: &str) -> Option<f64> {
    let machine_progress = line.split_once('=').and_then(|(key, value)| match key {
        "out_time_us" | "out_time_ms" => value
            .parse::<f64>()
            .ok()
            .map(|microseconds| microseconds / 1_000_000.0),
        "out_time" => parse_timecode(value),
        _ => None,
    });
    machine_progress.or_else(|| parse_terminal_status_seconds(line))
}

fn parse_progress_frame(line: &str) -> Option<u64> {
    line.strip_prefix("frame=")?.trim().parse::<u64>().ok()
}

fn parse_progress_fps(line: &str) -> Option<f64> {
    let fps = line.strip_prefix("fps=")?.trim().parse::<f64>().ok()?;
    (fps.is_finite() && fps >= 0.0).then_some(fps)
}

fn progress_position(
    line: &str,
    expected_duration: Option<f64>,
    expected_frames: Option<u64>,
) -> Option<(f32, f64)> {
    parse_progress_seconds(line)
        .filter(|seconds| *seconds >= 0.0)
        .and_then(|seconds| {
            expected_duration.map(|duration| {
                let progress = (seconds / duration).clamp(0.0, 1.0) as f32;
                (progress, seconds)
            })
        })
        .or_else(|| {
            parse_progress_frame(line).and_then(|frame| {
                expected_frames.map(|total_frames| {
                    let progress = (frame as f64 / total_frames as f64).clamp(0.0, 1.0) as f32;
                    let encoded_seconds = expected_duration
                        .map(|duration| duration * progress as f64)
                        .unwrap_or_default();
                    (progress, encoded_seconds)
                })
            })
        })
}

fn parse_terminal_status_seconds(line: &str) -> Option<f64> {
    let (_, after_time) = line.split_once("time=")?;
    let value = after_time.split_whitespace().next()?;
    (value != "N/A").then(|| parse_timecode(value)).flatten()
}

struct ProgressFile {
    path: PathBuf,
}

impl ProgressFile {
    fn new(file_index: usize) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            path: std::env::temp_dir().join(format!(
                "bffmpeg-progress-{}-{file_index}-{nonce}.log",
                std::process::id()
            )),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProgressFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct PassLogFiles {
    prefix: PathBuf,
}

impl PassLogFiles {
    fn new(file_index: usize) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            prefix: std::env::temp_dir().join(format!(
                "bffmpeg-pass-{}-{file_index}-{nonce}",
                std::process::id()
            )),
        }
    }

    fn prefix(&self) -> &Path {
        &self.prefix
    }
}

impl Drop for PassLogFiles {
    fn drop(&mut self) {
        let Some(parent) = self.prefix.parent() else {
            return;
        };
        let Some(prefix_name) = self.prefix.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if file_name.to_string_lossy().starts_with(prefix_name) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn read_new_progress_records(
    path: &Path,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    on_record: &mut impl FnMut(&str),
) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }

    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if length < *offset {
        *offset = 0;
        pending.clear();
    }
    file.seek(SeekFrom::Start(*offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    *offset += bytes.len() as u64;

    for byte in bytes {
        if matches!(byte, b'\r' | b'\n') {
            if !pending.is_empty() {
                let record = String::from_utf8_lossy(pending);
                on_record(&record);
                pending.clear();
            }
        } else {
            pending.push(byte);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        EncodeJob, EncodingOptions, ProgressFile, append_input_arguments, append_output_duration,
        apply_container_compatibility_arguments, apply_output_metadata_policy, batch_output_path,
        calculate_target_video_bitrate, command_without_window, effective_clip_window, encode_job,
        estimated_output_audio_bitrate, last_argument_value, normalize_two_pass_stream_mapping,
        parse_progress_fps, parse_progress_frame, parse_progress_seconds, preview_output_path,
        progress_position, read_new_progress_records, retain_video_only_mapping,
        sanitize_container_subtitles, strip_video_rate_control_arguments,
    };
    use crate::controllers::crop::CropRect;
    use crate::model::{AudioStreamInfo, OutputContainer};
    use crate::test_support::TestDirectory;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn applies_crop_before_advanced_scaling_during_encode() {
        let directory = TestDirectory::new();
        let input_path = directory.path().join("source.mkv");
        let output_path = directory.path().join("cropped.mkv");
        let mut fixture = command_without_window("ffmpeg");
        let fixture_status = fixture
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=12",
                "-t",
                "1",
                "-c:v",
                "mpeg4",
                "-y",
            ])
            .arg(&input_path)
            .status()
            .unwrap();
        assert!(fixture_status.success());
        let job = EncodeJob {
            input_path,
            file_name: "source.mkv".to_owned(),
            output_path: output_path.clone(),
            container: OutputContainer::Mkv,
            start_seconds: None,
            duration_seconds: None,
            target_duration_seconds: None,
        };
        let options = EncodingOptions {
            arguments: ["-map", "0:v:0", "-c:v", "mpeg4", "-vf", "scale=120:80"]
                .map(str::to_owned)
                .to_vec(),
            advanced_arguments: ["-vf", "scale=80:40"].map(str::to_owned).to_vec(),
            crop: Some(CropRect {
                x: 80,
                y: 40,
                width: 160,
                height: 90,
            }),
            ..Default::default()
        };
        let (sender, _receiver) = std::sync::mpsc::channel();
        encode_job(
            &job,
            &options,
            None,
            &crate::process::CancellationToken::default(),
            0,
            1,
            &sender,
        )
        .unwrap();
        let actual = crate::media::inspect(&output_path).unwrap();
        let dimensions = actual.info.video_dimensions.unwrap();
        assert_eq!((dimensions.width, dimensions.height), (80, 40));
    }

    #[test]
    fn reads_ffmpeg_progress_time() {
        assert_eq!(parse_progress_seconds("out_time_us=1500000"), Some(1.5));
        assert_eq!(
            parse_progress_seconds("out_time=00:00:02.250000"),
            Some(2.25)
        );
        assert_eq!(
            parse_progress_seconds(
                "frame= 120 fps=24 q=28.0 size=1024KiB time=00:00:05.25 bitrate=1.0kbits/s"
            ),
            Some(5.25)
        );
        assert_eq!(parse_progress_frame("frame=34406"), Some(34_406));
        assert_eq!(parse_progress_fps("fps=707.47"), Some(707.47));
    }

    #[test]
    fn reads_only_new_records_from_a_growing_progress_file() {
        let path = std::env::temp_dir().join(format!(
            "bffmpeg-progress-reader-test-{}.log",
            std::process::id()
        ));
        fs::write(&path, b"out_time=00:00:00.25\n").expect("first progress record");
        let mut offset = 0;
        let mut pending = Vec::new();
        let mut records = Vec::new();
        read_new_progress_records(&path, &mut offset, &mut pending, &mut |record| {
            records.push(record.to_owned())
        })
        .expect("first read");
        OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open progress file")
            .write_all(b"out_time=00:00:00.50\n")
            .expect("second progress record");
        read_new_progress_records(&path, &mut offset, &mut pending, &mut |record| {
            records.push(record.to_owned())
        })
        .expect("second read");
        let _ = fs::remove_file(path);
        assert_eq!(records.len(), 2);
        assert_eq!(parse_progress_seconds(&records[1]), Some(0.5));
    }

    #[test]
    #[ignore = "requires the locally installed ffmpeg executable"]
    fn reads_a_live_ffmpeg_progress_file_on_windows() {
        let progress_file = ProgressFile::new(999);
        let mut command = command_without_window("ffmpeg");
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=24",
                "-t",
                "2",
                "-stats_period",
                "0.2",
                "-progress",
            ])
            .arg(progress_file.path())
            .args(["-nostats", "-loglevel", "error", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("start ffmpeg fixture");
        let mut offset = 0;
        let mut pending = Vec::new();
        let mut samples = Vec::new();
        loop {
            read_new_progress_records(
                progress_file.path(),
                &mut offset,
                &mut pending,
                &mut |record| {
                    if let Some(seconds) = parse_progress_seconds(record) {
                        samples.push(seconds);
                    }
                },
            )
            .expect("read live progress");
            if child.try_wait().expect("monitor ffmpeg").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(samples.iter().any(|seconds| *seconds > 0.25));
        assert!(samples.iter().any(|seconds| *seconds > 1.0));
    }

    #[test]
    #[ignore = "requires the locally installed FFmpeg with SVT-AV1"]
    fn encodes_a_target_sized_svt_av1_webm() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let fixture_directory = std::env::temp_dir().join(format!(
            "bffmpeg-target-size-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&fixture_directory).expect("fixture directory");
        let input_path = fixture_directory.join("input.mkv");
        let output_path = fixture_directory.join("output.webm");
        let chapters_path = fixture_directory.join("chapters.ffmeta");
        let subtitles_path = fixture_directory.join("subtitles.srt");
        fs::write(
            &chapters_path,
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=5000\ntitle=Full source\n",
        )
        .expect("chapter fixture");
        fs::write(
            &subtitles_path,
            "1\n00:00:00,000 --> 00:00:05,000\nLong subtitle cue\n",
        )
        .expect("subtitle fixture");
        let mut fixture_command = command_without_window("ffmpeg");
        fixture_command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=5:size=320x180:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=5",
                "-f",
                "ffmetadata",
                "-i",
            ])
            .arg(&chapters_path)
            .args(["-f", "srt", "-i"])
            .arg(&subtitles_path)
            .args([
                "-map",
                "1:a",
                "-map",
                "1:a",
                "-map",
                "3:s",
                "-map",
                "0:v",
                "-map_metadata",
                "2",
                "-map_chapters",
                "2",
                "-c:v",
                "ffv1",
                "-c:a",
                "pcm_s16le",
                "-c:s",
                "srt",
            ])
            .arg(&input_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let fixture_status = fixture_command.status().expect("generate fixture");
        assert!(fixture_status.success());

        let arguments = apply_output_metadata_policy(
            [
                "-map",
                "0",
                "-c:v",
                "libsvtav1",
                "-preset",
                "13",
                "-crf",
                "32",
                "-pix_fmt",
                "yuv420p10le",
                "-c:a",
                "libopus",
                "-b:a",
                "64k",
                "-c:s",
                "webvtt",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        );
        let job = EncodeJob {
            input_path,
            file_name: "input.mkv".to_owned(),
            output_path: output_path.clone(),
            container: OutputContainer::Webm,
            start_seconds: Some(1.0),
            duration_seconds: Some(2.0),
            target_duration_seconds: None,
        };
        let (sender, _receiver) = std::sync::mpsc::channel();

        encode_job(
            &job,
            &EncodingOptions {
                arguments,
                ..Default::default()
            },
            Some(500_000),
            &crate::process::CancellationToken::default(),
            0,
            1,
            &sender,
        )
        .expect("target-size encode");

        let output_size = fs::metadata(&output_path).expect("output metadata").len();
        assert!(output_size > 0);
        assert!(output_size <= 500_000);
        let duration_output = command_without_window("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration:chapter=start_time,end_time",
                "-of",
                "json",
            ])
            .arg(&output_path)
            .output()
            .expect("probe clipped output");
        assert!(duration_output.status.success());
        let probe: serde_json::Value =
            serde_json::from_slice(&duration_output.stdout).expect("clipped output probe JSON");
        let output_duration = probe["format"]["duration"]
            .as_str()
            .and_then(|duration| duration.parse::<f64>().ok())
            .expect("output duration");
        assert!((1.8..=2.1).contains(&output_duration));
        assert!(
            probe["chapters"]
                .as_array()
                .is_none_or(|chapters| chapters.is_empty()),
            "clipped outputs must not inherit chapters beyond their stream duration"
        );
        let _ = fs::remove_dir_all(fixture_directory);
    }

    #[test]
    fn reads_duration_from_stream_tags_when_container_duration_is_missing() {
        let probe = br#"{
            "format": {},
            "streams": [{
                "codec_type": "video",
                "duration": "N/A",
                "tags": {"DURATION-eng": "00:23:55.017000000"}
            }]
        }"#;
        assert_eq!(
            crate::media::parse_inspection_fixture(probe)
                .info
                .duration_seconds,
            Some(1_435.017)
        );
    }

    #[test]
    fn reads_total_frames_for_timestamp_free_nvenc_progress() {
        let probe = br#"{
            "format": {"duration": "1435.017"},
            "streams": [{
                "codec_type": "video",
                "avg_frame_rate": "24000/1001",
                "r_frame_rate": "24000/1001",
                "tags": {"NUMBER_OF_FRAMES": "34406"}
            }]
        }"#;
        let progress = crate::media::parse_inspection_fixture(probe);
        assert_eq!(progress.total_frames, Some(34_406));
        assert!((progress.info.video_frame_rate.expect("frame rate") - 23.976).abs() < 0.001);

        let (file_progress, encoded_seconds) =
            progress_position("frame=17203", Some(1_435.017), Some(34_406))
                .expect("frame-based position");
        assert!((file_progress - 0.5).abs() < f32::EPSILON);
        assert!((encoded_seconds - 717.5085).abs() < 0.001);
        assert_eq!(
            progress_position("out_time=N/A", Some(1_435.017), Some(34_406)),
            None
        );
    }

    #[test]
    fn appends_track_statistics_cleanup_to_output_arguments() {
        let arguments = apply_output_metadata_policy(vec!["-c:v".to_owned(), "libx265".to_owned()]);
        assert!(arguments.ends_with(&["-metadata:s".to_owned(), "DURATION-eng=".to_owned()]));
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["-metadata:s", "BPS="])
        );
    }

    #[test]
    fn calculates_video_budget_with_size_headroom_and_audio() {
        let video_bitrate = calculate_target_video_bitrate(20_000_000, 60.0, 128_000)
            .expect("20 MB should leave a video budget");

        assert_eq!(video_bitrate, 2_423_261);
        assert!(calculate_target_video_bitrate(4_000_000, 600.0, 128_000).is_err());
    }

    #[test]
    fn clip_duration_drives_the_target_size_bitrate_budget() {
        let (start, clipped_duration) =
            effective_clip_window(100.0, Some(90.0), Some(20.0)).expect("clamped clip");
        assert_eq!(start, 90.0);
        assert_eq!(clipped_duration, 10.0);

        let clipped_bitrate = calculate_target_video_bitrate(20_000_000, clipped_duration, 128_000)
            .expect("clipped budget");
        let full_bitrate =
            calculate_target_video_bitrate(20_000_000, 100.0, 128_000).expect("full budget");
        assert!(clipped_bitrate > full_bitrate * 9);
    }

    #[test]
    fn budgets_only_the_selected_reencoded_audio_tracks() {
        let streams = vec![
            AudioStreamInfo {
                index: 1,
                language: Some("eng".to_owned()),
                codec: "aac".to_owned(),
                bitrate: Some(192_000),
                bitrate_is_estimated: false,
                channels: Some(2),
            },
            AudioStreamInfo {
                index: 2,
                language: Some("jpn".to_owned()),
                codec: "aac".to_owned(),
                bitrate: Some(192_000),
                bitrate_is_estimated: false,
                channels: Some(2),
            },
        ];
        let arguments = [
            "-map", "0", "-map", "-0:a", "-map", "0:a:1?", "-c:a:0", "libopus", "-b:a:0", "96k",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();

        assert_eq!(estimated_output_audio_bitrate(&streams, &arguments), 96_000);
    }

    #[test]
    fn target_size_rate_control_replaces_quality_arguments() {
        let mut arguments = [
            "-c:v",
            "libsvtav1",
            "-crf",
            "32",
            "-b:v",
            "1000k",
            "-maxrate",
            "1500k",
            "-bufsize",
            "3000k",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();

        strip_video_rate_control_arguments(&mut arguments);

        assert_eq!(last_argument_value(&arguments, "-c:v"), Some("libsvtav1"));
        for option in ["-crf", "-b:v", "-maxrate", "-bufsize"] {
            assert!(last_argument_value(&arguments, option).is_none());
        }
    }

    #[test]
    fn two_pass_mapping_keeps_video_at_output_index_zero() {
        let mut arguments = [
            "-map",
            "0",
            "-map",
            "-0:a",
            "-map",
            "0:a:1?",
            "-c:v",
            "libsvtav1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();

        assert!(normalize_two_pass_stream_mapping(&mut arguments));
        let maps = super::argument_values(&arguments, "-map");
        assert_eq!(maps.first(), Some(&"0:v?"));
        assert!(maps.contains(&"0:a:1?"));
        assert!(maps.ends_with(&["-0:a", "0:a:1?"]));

        retain_video_only_mapping(&mut arguments);
        assert_eq!(super::argument_values(&arguments, "-map"), vec!["0:v?"]);
    }

    #[test]
    fn generates_safe_output_names() {
        let input = Path::new(r"D:\media\Episode 01.mkv");
        let output_directory = Path::new(r"D:\media\out");
        assert_eq!(
            batch_output_path(output_directory, input, "mp4"),
            Path::new(r"D:\media\out\Episode 01.mp4")
        );
        assert_eq!(
            preview_output_path(output_directory, input, "mkv"),
            Path::new(r"D:\media\out\Episode 01_preview.mkv")
        );
    }

    #[test]
    fn sanitizes_subtitles_for_mp4_container() {
        let mut arguments = vec![
            "-c:v".to_owned(),
            "libx264".to_owned(),
            "-c:s".to_owned(),
            "copy".to_owned(),
        ];
        sanitize_container_subtitles(&mut arguments, &[], OutputContainer::Mp4);
        assert_eq!(arguments, vec!["-c:v", "libx264", "-c:s", "mov_text"]);
    }

    #[test]
    fn container_compatibility_adds_dn_and_mp4_hevc_flags() {
        let mut mp4_hevc = vec!["-map".to_owned(), "0".to_owned(), "-c:v".to_owned(), "libx265".to_owned()];
        apply_container_compatibility_arguments(&mut mp4_hevc, OutputContainer::Mp4);
        assert!(mp4_hevc.iter().any(|arg| arg == "-dn"));
        assert_eq!(last_argument_value(&mp4_hevc, "-tag:v"), Some("hvc1"));
        assert_eq!(last_argument_value(&mp4_hevc, "-movflags"), Some("+faststart"));

        let mut mkv_hevc = vec!["-map".to_owned(), "0".to_owned(), "-c:v".to_owned(), "libx265".to_owned()];
        apply_container_compatibility_arguments(&mut mkv_hevc, OutputContainer::Mkv);
        assert!(mkv_hevc.iter().any(|arg| arg == "-dn"));
        assert!(last_argument_value(&mkv_hevc, "-tag:v").is_none());
        assert!(last_argument_value(&mkv_hevc, "-movflags").is_none());

        let mut custom_mp4 = vec![
            "-c:v".to_owned(),
            "hevc_nvenc".to_owned(),
            "-tag:v".to_owned(),
            "hev1".to_owned(),
            "-movflags".to_owned(),
            "+frag_keyframe".to_owned(),
            "-dn".to_owned(),
        ];
        apply_container_compatibility_arguments(&mut custom_mp4, OutputContainer::Mp4);
        assert_eq!(custom_mp4.iter().filter(|arg| *arg == "-dn").count(), 1);
        assert_eq!(last_argument_value(&custom_mp4, "-tag:v"), Some("hev1"));
        assert_eq!(last_argument_value(&custom_mp4, "-movflags"), Some("+frag_keyframe"));
    }

    #[test]
    fn trimmed_command_adds_output_zero_seek_and_avoid_negative_ts() {
        let trimmed = EncodeJob {
            input_path: Path::new("in.mp4").to_path_buf(),
            file_name: "in.mp4".to_owned(),
            output_path: Path::new("out.mkv").to_path_buf(),
            container: OutputContainer::Mkv,
            start_seconds: Some(1.5),
            duration_seconds: Some(2.0),
            target_duration_seconds: None,
        };
        let mut command = command_without_window("ffmpeg");
        append_input_arguments(&mut command, &trimmed);
        append_output_duration(&mut command, &trimmed);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let i_pos = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args.get(i_pos - 2).map(String::as_str), Some("-ss"));
        assert_eq!(args.get(i_pos - 1).map(String::as_str), Some("1.500"));
        assert_eq!(args.get(i_pos + 2).map(String::as_str), Some("-ss"));
        assert_eq!(args.get(i_pos + 3).map(String::as_str), Some("0"));
        assert!(args.windows(2).any(|w| w == ["-avoid_negative_ts", "make_zero"]));

        let untrimmed = EncodeJob {
            start_seconds: None,
            ..trimmed
        };
        let mut command2 = command_without_window("ffmpeg");
        append_input_arguments(&mut command2, &untrimmed);
        append_output_duration(&mut command2, &untrimmed);
        let args2: Vec<_> = command2
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args2.iter().any(|arg| arg == "-ss"));
        assert!(!args2.iter().any(|arg| arg == "-avoid_negative_ts"));
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn trimmed_h265_copy_audio_starts_near_zero_in_mkv_and_mp4() {
        let directory = TestDirectory::new();
        let input_path = directory.path().join("phone_34fps.mp4");
        let mut fixture = command_without_window("ffmpeg");
        let status = fixture
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=34:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=4",
                "-c:v",
                "libx265",
                "-g",
                "100",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-y",
            ])
            .arg(&input_path)
            .status()
            .unwrap();
        assert!(status.success());

        for (extension, container) in [("mkv", OutputContainer::Mkv), ("mp4", OutputContainer::Mp4)]
        {
            let output_path = directory.path().join(format!("trimmed.{extension}"));
            let job = EncodeJob {
                input_path: input_path.clone(),
                file_name: "phone_34fps.mp4".to_owned(),
                output_path: output_path.clone(),
                container,
                start_seconds: Some(1.5),
                duration_seconds: Some(1.5),
                target_duration_seconds: None,
            };
            let options = EncodingOptions {
                copy_all_audio: true,
                arguments: [
                    "-map",
                    "0",
                    "-c:v",
                    "libx265",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "28",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-c:a",
                    "copy",
                    "-c:s",
                    "copy",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                ..Default::default()
            };
            let (sender, _receiver) = std::sync::mpsc::channel();
            encode_job(
                &job,
                &options,
                None,
                &crate::process::CancellationToken::default(),
                0,
                1,
                &sender,
            )
            .unwrap();

            let probe = command_without_window("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=start_time,codec_tag_string:format=duration",
                    "-of",
                    "json",
                ])
                .arg(&output_path)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let parsed: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let video_start: f64 = parsed["streams"][0]["start_time"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let format_duration: f64 = parsed["format"]["duration"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(video_start < 0.1, "{extension} video_start={video_start}");
            assert!(
                (1.3..=1.8).contains(&format_duration),
                "{extension} format_duration={format_duration}"
            );
            if container == OutputContainer::Mp4 {
                assert_eq!(parsed["streams"][0]["codec_tag_string"], "hvc1");
            }
        }
    }
}

impl Drop for EncodingController {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::media::parse_inspection_fixture;
    use crate::test_support::TestDirectory;

    fn streams() -> MediaInspection {
        parse_inspection_fixture(br#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264"},
            {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"fra"}},
            {"index":2,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle","tags":{"language":"eng"}},
            {"index":5,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"eng"}},
            {"index":6,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}
        ]}"#)
    }
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn maps_audio_language_and_subtitles_to_each_inputs_indexes() {
        let actual = streams();
        let mut audio = actual.info.audio_streams.clone();
        audio.reverse();
        let mut subtitles = actual.info.subtitle_streams.clone();
        subtitles[0].index = 3;
        subtitles[1].index = 4;
        let options = EncodingOptions {
            arguments: args(&[
                "-map", "0", "-map", "-0:a", "-map", "0:a:0?", "-map", "-0:s", "-map", "0:4?",
            ]),
            audio_reference: Some(audio),
            subtitle_reference: Some(subtitles),
            ..Default::default()
        };
        let resolved = options.resolve(&actual).unwrap();
        assert_eq!(
            argument_values(&resolved, "-map"),
            vec!["0", "-0:a", "0:a:1", "-0:s", "0:6"]
        );
        let mut missing = actual;
        missing.info.subtitle_streams.pop();
        assert!(
            options.resolve(&missing).is_err(),
            "never silently map an unrelated or missing track"
        );
    }

    #[test]
    fn resolves_duplicate_subtitles_once_each() {
        let mut actual = streams();
        let text = actual.info.subtitle_streams[1].clone();
        actual.info.subtitle_streams = vec![text.clone(), SubtitleStreamInfo { index: 9, ..text }];
        let reference = vec![
            SubtitleStreamInfo {
                index: 3,
                ..actual.info.subtitle_streams[0].clone()
            },
            SubtitleStreamInfo {
                index: 4,
                ..actual.info.subtitle_streams[1].clone()
            },
        ];
        let options = EncodingOptions {
            arguments: args(&["-map", "0:3?", "-map", "0:4?"]),
            subtitle_reference: Some(reference),
            ..Default::default()
        };
        assert_eq!(
            argument_values(&options.resolve(&actual).unwrap(), "-map"),
            vec!["0:6", "0:9"]
        );
    }

    #[test]
    fn bitmap_policy_uses_output_ordinal_and_preserves_text_tracks() {
        let actual = streams();
        let mut mkv = args(&["-map", "0:6", "-map", "0:2", "-c:s", "webvtt"]);
        sanitize_container_subtitles(
            &mut mkv,
            &actual.info.subtitle_streams,
            OutputContainer::Mkv,
        );
        assert_eq!(last_argument_value(&mkv, "-c:s:1"), Some("copy"));
        assert_eq!(last_argument_value(&mkv, "-c:s"), Some("webvtt"));
        for (container, codec) in [
            (OutputContainer::Mp4, "mov_text"),
            (OutputContainer::Webm, "webvtt"),
        ] {
            let mut arguments = args(&["-map", "0", "-c:s", "subrip", "-c:s:0", "copy"]);
            sanitize_container_subtitles(&mut arguments, &actual.info.subtitle_streams, container);
            assert!(argument_values(&arguments, "-map").contains(&"-0:2?"));
            assert!(!argument_values(&arguments, "-map").contains(&"-0:6?"));
            assert_eq!(last_argument_value(&arguments, "-c:s"), Some(codec));
            assert_eq!(last_argument_value(&arguments, "-c:s:0"), Some(codec));
        }
    }

    fn run_fixture(command: &mut Command) {
        let output = command.output().expect("FFmpeg fixture command");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn generate_input(path: &Path, reordered: bool) {
        let directory = path.parent().unwrap();
        let english = directory.join("english.srt");
        let french = directory.join("french.srt");
        fs::write(&english, "1\n00:00:00,000 --> 00:00:00,900\nEnglish\n").unwrap();
        fs::write(&french, "1\n00:00:00,000 --> 00:00:00,900\nFrench\n").unwrap();
        let mut command = ffmpeg_command();
        command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=1:size=64x64:rate=12",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
            ])
            .arg("-i")
            .arg(english)
            .arg("-i")
            .arg(french);
        let maps = if reordered {
            ["3:s", "2:s", "1:a", "0:v", "1:a"]
        } else {
            ["0:v", "1:a", "1:a", "2:s", "3:s"]
        };
        for map in maps {
            command.args(["-map", map]);
        }
        command
            .args([
                "-metadata:s:a:0",
                if reordered {
                    "language=fra"
                } else {
                    "language=eng"
                },
                "-metadata:s:a:1",
                if reordered {
                    "language=eng"
                } else {
                    "language=fra"
                },
                "-metadata:s:s:0",
                if reordered {
                    "language=fra"
                } else {
                    "language=eng"
                },
                "-metadata:s:s:1",
                if reordered {
                    "language=eng"
                } else {
                    "language=fra"
                },
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-b:a",
                "32k",
                "-c:s",
                "srt",
                "-t",
                "1",
            ])
            .arg(path);
        run_fixture(&mut command);
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg with SVT-AV1"]
    fn snip_skips_attached_jpeg_and_keeps_ac3_in_av1_output() {
        let directory = TestDirectory::new();
        let cover = directory.path().join("cover.jpg");
        let input = directory.path().join("movie.mkv");
        run_fixture(
            ffmpeg_command()
                .args(["-f", "lavfi", "-i", "color=size=120x160", "-frames:v", "1"])
                .arg(&cover),
        );
        run_fixture(
            ffmpeg_command()
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=duration=6:size=320x240:rate=30000/1001",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=6:sample_rate=48000",
                    "-c:v",
                    "mpeg2video",
                    "-c:a",
                    "ac3",
                    "-attach",
                ])
                .arg(&cover)
                .args(["-metadata:s:t:0", "mimetype=image/jpeg"])
                .arg(&input),
        );
        assert_eq!(media::inspect(&input).unwrap().attached_pictures, [1]);
        for budget in [None, Some(300_000)] {
            let output = directory.path().join(if budget.is_some() {
                "target.mkv"
            } else {
                "clip.mkv"
            });
            let job = EncodeJob {
                input_path: input.clone(),
                file_name: "movie.mkv".into(),
                output_path: output.clone(),
                container: OutputContainer::Mkv,
                start_seconds: Some(1.06),
                duration_seconds: Some(3.0),
                target_duration_seconds: None,
            };
            let options = EncodingOptions {
                arguments: args(&[
                    "-map",
                    "0",
                    "-c:v",
                    "libsvtav1",
                    "-preset",
                    "10",
                    "-crf",
                    "28",
                    "-pix_fmt",
                    "yuv420p10le",
                ]),
                copy_all_audio: true,
                ..Default::default()
            };
            let (sender, _receiver) = mpsc::channel();
            encode_job(
                &job,
                &options,
                budget,
                &CancellationToken::default(),
                0,
                1,
                &sender,
            )
            .unwrap();
            let result = media::inspect(&output).unwrap();
            assert_eq!(result.info.video_codec.as_deref(), Some("av1"));
            assert_eq!(result.info.audio_streams[0].codec, "ac3");
            assert!((result.info.duration_seconds.unwrap() - 3.0).abs() < 0.1);
            let probe = command_without_window("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v",
                    "-show_entries",
                    "stream=codec_name",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "av1");
        }
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg with SVT-AV1"]
    fn av1_copies_both_audio_tracks_in_mkv_and_mp4_and_uses_opus_in_webm() {
        let directory = TestDirectory::new();
        let input = directory.path().join("input.mkv");
        generate_input(&input, false);
        let config: crate::model::Config =
            serde_json::from_str(include_str!("../../config.json")).unwrap();
        let preset = &config.profiles["AV1 SVT 10bit Fast"];
        for container in [
            OutputContainer::Mkv,
            OutputContainer::Mp4,
            OutputContainer::Webm,
        ] {
            let output = directory
                .path()
                .join(format!("encoded.{}", container.extension()));
            let job = EncodeJob {
                input_path: input.clone(),
                file_name: "input.mkv".into(),
                output_path: output.clone(),
                container,
                start_seconds: None,
                duration_seconds: None,
                target_duration_seconds: None,
            };
            let options = EncodingOptions {
                arguments: preset.ffmpeg_args.clone(),
                advanced_arguments: args(&["-codec:a:0", "libopus", "-b:a:0", "96k"]),
                copy_all_audio: !container.requires_opus_audio(),
                ..Default::default()
            };
            let (sender, _receiver) = mpsc::channel();
            encode_job(
                &job,
                &options,
                None,
                &CancellationToken::default(),
                0,
                1,
                &sender,
            )
            .unwrap();
            let inspected = media::inspect(&output).unwrap();
            let tracks = &inspected.info.audio_streams;
            assert_eq!(tracks.len(), 2);
            let expected = if container.requires_opus_audio() {
                "opus"
            } else {
                "aac"
            };
            assert!(tracks.iter().all(|track| track.codec == expected));
            assert_eq!(tracks[0].language.as_deref(), Some("eng"));
            assert_eq!(tracks[1].language.as_deref(), Some("fra"));
        }
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn batch_rescan_keeps_custom_settings_when_the_reference_file_changes() {
        use crate::controllers::audio::{AudioChannels, AudioCodec, AudioController};
        use crate::controllers::subtitles::SubtitlesController;
        let directory = TestDirectory::new();
        let mut model = crate::test_support::model();
        for (name, reordered) in [("first.mkv", false), ("second.mkv", true)] {
            let path = directory.path().join(name);
            generate_input(&path, reordered);
            model.video_files.push(VideoFile {
                name: name.into(),
                path,
                size_bytes: 0,
                selected_for_batch: true,
            });
        }
        let mut audio = AudioController::default();
        audio.passthrough_all_audio = false;
        let mut subtitles = SubtitlesController::default();
        subtitles.passthrough_all_subtitles = false;
        let rescan = |model: &crate::model::AppModel,
                      audio: &mut AudioController,
                      subtitles: &mut SubtitlesController| {
            audio.refresh_for_folder(model);
            subtitles.refresh_for_folder(model);
            let deadline = Instant::now() + Duration::from_secs(10);
            while audio.is_scanning() || subtitles.is_scanning() {
                assert!(Instant::now() < deadline);
                audio.poll_scan();
                subtitles.poll_scan();
                thread::sleep(Duration::from_millis(5));
            }
        };
        rescan(&model, &mut audio, &mut subtitles);
        let (_, tracks) = audio.view_parts();
        tracks[0].codec = AudioCodec::Ac3;
        tracks[0].bitrate_kbps = 320;
        tracks[0].channels = AudioChannels::Mono;
        tracks[1].selected = false;
        subtitles.view_parts().1[0] = true;

        model.video_files[0].selected_for_batch = false;
        rescan(&model, &mut audio, &mut subtitles);
        assert_eq!(
            audio.mapping_reference().unwrap().unwrap()[1]
                .language
                .as_deref(),
            Some("eng")
        );
        let (_, tracks) = audio.view_parts();
        assert!(!tracks[0].selected);
        assert!(tracks[1].selected && tracks[1].codec == AudioCodec::Ac3);
        assert_eq!(tracks[1].bitrate_kbps, 320);
        assert_eq!(tracks[1].channels, AudioChannels::Mono);
        assert_eq!(subtitles.view_parts().1, [false, true]);
        assert_eq!(
            subtitles.mapping_reference().unwrap().unwrap()[1]
                .language
                .as_deref(),
            Some("eng")
        );
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn encodes_reordered_audio_and_subtitles_without_changing_selected_language() {
        let directory = TestDirectory::new();
        let first = directory.path().join("first.mkv");
        let second = directory.path().join("second.mkv");
        generate_input(&first, false);
        generate_input(&second, true);
        let reference = media::inspect(&first).unwrap();
        let options = EncodingOptions {
            arguments: args(&[
                "-map", "0", "-map", "-0:a", "-map", "0:a:0?", "-map", "-0:s", "-map", "0:3?",
                "-c:v", "copy", "-c:a", "copy", "-c:s", "copy",
            ]),
            audio_reference: Some(reference.info.audio_streams.clone()),
            subtitle_reference: Some(reference.info.subtitle_streams.clone()),
            ..Default::default()
        };
        for (index, path) in [first, second].into_iter().enumerate() {
            let output = directory.path().join(format!("encoded-{index}.mkv"));
            let job = EncodeJob {
                input_path: path,
                file_name: "fixture".to_owned(),
                output_path: output.clone(),
                container: OutputContainer::Mkv,
                start_seconds: None,
                duration_seconds: None,
                target_duration_seconds: None,
            };
            let (sender, _receiver) = mpsc::channel();
            encode_job(
                &job,
                &options,
                None,
                &CancellationToken::default(),
                index,
                2,
                &sender,
            )
            .unwrap();
            let inspection = media::inspect(&output).unwrap();
            assert_eq!(inspection.info.audio_streams.len(), 1);
            assert_eq!(
                inspection.info.audio_streams[0].language.as_deref(),
                Some("eng")
            );
            assert_eq!(inspection.info.subtitle_streams.len(), 1);
            assert_eq!(
                inspection.info.subtitle_streams[0].language.as_deref(),
                Some("eng")
            );
        }
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn cancel_stops_running_ffmpeg_and_does_not_start_next_batch_file() {
        let directory = TestDirectory::new();
        let first = directory.path().join("first.mkv");
        let second = directory.path().join("second.mkv");
        generate_input(&first, false);
        fs::copy(&first, &second).unwrap();
        let output = directory.path().join("out");
        let files = [first, second]
            .into_iter()
            .map(|path| VideoFile {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                path,
                size_bytes: 0,
                selected_for_batch: true,
            })
            .collect();
        let mut controller = EncodingController::default();
        controller
            .start_batch(
                files,
                output.clone(),
                OutputContainer::Mkv,
                EncodingOptions {
                    // A real-time additional input makes the active child long-lived.
                    arguments: args(&[
                        "-re",
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc2=duration=30:size=64x64:rate=12",
                        "-map",
                        "1:v",
                        "-c:v",
                        "mpeg4",
                    ]),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut progressed = false;
        while Instant::now() < deadline {
            if let Some(message) = controller.poll() {
                panic!("encode ended before cancellation: {message}");
            }
            if controller
                .progress()
                .is_some_and(|progress| progress.encoded_seconds > 0.0)
            {
                progressed = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let started = Instant::now();
        controller.cancel();
        let message = loop {
            if let Some(message) = controller.poll() {
                break message;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "cancellation timed out"
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            progressed,
            "FFmpeg must produce progress before cancellation"
        );
        assert!(message.starts_with("Encoding cancelled."), "{message}");
        assert!(!controller.is_running());
        assert!(!output.join("second.mkv").exists());
        drop(controller); // Joining the worker ensures the child has been reaped.
        // Windows refuses this exclusive write if the child still owns the output.
        let file = output.join("first.mkv");
        assert!(file.exists());
        fs::remove_file(file).unwrap();
    }
}
