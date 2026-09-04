use crate::controllers::files::{probe_audio_streams, probe_subtitle_streams};
use crate::controllers::video::ClipSettings;
use crate::model::{AudioStreamInfo, OutputContainer, VideoFile};
use crate::process::{SleepInhibitor, output_with_timeout};
use serde::Deserialize;
use std::collections::BTreeMap;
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

pub struct EncodingController {
    progress: Option<EncodingProgress>,
    update_receiver: Option<Receiver<EncodingUpdate>>,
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
}

impl Default for EncodingController {
    fn default() -> Self {
        Self {
            progress: None,
            update_receiver: None,
        }
    }
}

impl EncodingController {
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
        ffmpeg_args: Vec<String>,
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
            ffmpeg_args,
            target_size_megabytes,
        )
    }

    pub fn start_batch(
        &mut self,
        video_files: Vec<VideoFile>,
        output_directory: PathBuf,
        container: OutputContainer,
        ffmpeg_args: Vec<String>,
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
        self.start(
            EncodingKind::Batch,
            jobs,
            ffmpeg_args,
            target_size_megabytes,
        )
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
        ffmpeg_args: Vec<String>,
        target_size_megabytes: Option<f64>,
    ) -> Result<(), String> {
        if self.is_running() {
            return Err("An encode is already in progress.".to_owned());
        }
        let ffmpeg_args = apply_output_metadata_policy(ffmpeg_args);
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

        thread::spawn(move || {
            let _sleep_inhibitor = SleepInhibitor::acquire();
            for (index, job) in jobs.iter().enumerate() {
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
                    &ffmpeg_args,
                    target_size_bytes,
                    kind,
                    index,
                    total_files,
                    &sender,
                ) {
                    let _ = sender.send(EncodingUpdate::Failed(error));
                    return;
                }
            }

            let _ = sender.send(EncodingUpdate::Completed { kind, total_files });
        });
        Ok(())
    }
}

fn encode_job(
    job: &EncodeJob,
    ffmpeg_args: &[String],
    target_size_bytes: Option<u64>,
    kind: EncodingKind,
    file_index: usize,
    total_files: usize,
    sender: &mpsc::Sender<EncodingUpdate>,
) -> Result<(), String> {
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
    let progress_probe = probe_progress_info(&job.input_path)?;
    let windowed = job.start_seconds.is_some() || job.duration_seconds.is_some();
    let mut effective_job = job.clone();
    let expected_duration = if windowed {
        if let Some(source_duration) = progress_probe.duration_seconds {
            let (start_seconds, duration_seconds) =
                effective_clip_window(source_duration, job.start_seconds, job.duration_seconds)?;
            effective_job.start_seconds = Some(start_seconds);
            effective_job.duration_seconds = Some(duration_seconds);
            Some(duration_seconds)
        } else {
            job.duration_seconds
        }
    } else {
        progress_probe.duration_seconds
    };
    let expected_frames = windowed
        .then_some(expected_duration)
        .flatten()
        .and_then(|duration| {
            progress_probe
                .frame_rate
                .map(|frame_rate| (duration * frame_rate).round() as u64)
        })
        .or(progress_probe.total_frames)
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
            build_target_size_plan(&job.input_path, ffmpeg_args, target_bytes, duration)
        })
        .transpose()?;
    let mut job_arguments = target_plan
        .as_ref()
        .map(|plan| plan.arguments.clone())
        .unwrap_or_else(|| ffmpeg_args.to_vec());
    sanitize_container_subtitles(&mut job_arguments, &job.input_path, job.container);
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
    )?;

    if windowed {
        let _ = sender.send(EncodingUpdate::Phase(
            "Validating clipped output metadata".to_owned(),
        ));
        validate_clipped_output(
            &job.output_path,
            expected_duration.ok_or_else(|| {
                format!(
                    "Could not validate the clip duration for {}.",
                    job.file_name
                )
            })?,
        )?;
    }

    let _ = sender.send(EncodingUpdate::FileProgress {
        file_progress: 1.0,
        overall_progress: (file_index + 1) as f32 / total_files as f32,
        encoded_seconds: expected_duration.unwrap_or_default(),
        duration_seconds: expected_duration,
    });
    let _ = kind;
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
}

fn append_output_duration(command: &mut Command, job: &EncodeJob) {
    if let Some(duration_seconds) = job.duration_seconds {
        command.args(["-t", &format_seconds(duration_seconds)]);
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
) -> Result<(), String> {
    let mut child = command.spawn().map_err(|error| {
        format!(
            "Could not start ffmpeg for {}. Ensure FFmpeg is installed and in PATH. ({error})",
            job.file_name
        )
    })?;
    let stderr = child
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
            .try_wait()
            .map_err(|error| format!("Could not monitor ffmpeg for {}: {error}", job.file_name))?
        {
            Some(status) => break status,
            None => {
                if last_progress_at.get().elapsed() >= FFMPEG_STALL_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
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
    input_path: &Path,
    ffmpeg_args: &[String],
    target_bytes: u64,
    duration_seconds: f64,
) -> Result<TargetSizePlan, String> {
    if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return Err("Target-size mode needs a usable source duration.".to_owned());
    }

    let audio_streams = probe_audio_streams(input_path).unwrap_or_default();
    let audio_bitrate = estimated_output_audio_bitrate(&audio_streams, ffmpeg_args);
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

fn argument_values<'a>(arguments: &'a [String], option: &str) -> Vec<&'a str> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

fn normalize_two_pass_stream_mapping(arguments: &mut Vec<String>) -> bool {
    let maps = argument_values(arguments, "-map")
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let has_all_input_map = maps.iter().any(|map| map.trim_end_matches('?') == "0");
    if !has_all_input_map {
        return false;
    }

    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "-map" {
            arguments.drain(index..(index + 2).min(arguments.len()));
        } else {
            index += 1;
        }
    }

    for stream_type in ["v", "a", "s", "t", "d"] {
        let negative_all = maps
            .iter()
            .any(|map| map.trim_end_matches('?') == format!("-0:{stream_type}"));
        if !negative_all {
            arguments.extend(["-map".to_owned(), format!("0:{stream_type}?")]);
        }
        for map in maps.iter().filter(|map| {
            let selector = map.trim_start_matches('-').trim_end_matches('?');
            selector.starts_with(&format!("0:{stream_type}:"))
        }) {
            arguments.extend(["-map".to_owned(), map.clone()]);
        }
    }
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

fn last_argument_value<'a>(arguments: &'a [String], option: &str) -> Option<&'a str> {
    arguments
        .windows(2)
        .rev()
        .find(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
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

fn strip_argument(arguments: &mut Vec<String>, option: &str) {
    let mut index = 0;
    while index < arguments.len() {
        let matches = arguments[index] == option
            || arguments[index]
                .strip_prefix(option)
                .is_some_and(|suffix| suffix.starts_with(':'));
        if matches {
            arguments.drain(index..(index + 2).min(arguments.len()));
        } else {
            index += 1;
        }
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

#[derive(Default)]
struct ProgressProbe {
    duration_seconds: Option<f64>,
    total_frames: Option<u64>,
    frame_rate: Option<f64>,
}

fn probe_progress_info(path: &Path) -> Result<ProgressProbe, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,duration,nb_frames,avg_frame_rate,r_frame_rate:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(60))
        .map_err(|error| format!("Could not inspect {}: {error}", path.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "ffprobe could not inspect {}: {detail}",
            path.display()
        ));
    }
    parse_progress_probe(&output.stdout)
        .ok_or_else(|| format!("ffprobe returned invalid metadata for {}.", path.display()))
}

fn validate_clipped_output(path: &Path, expected_duration: f64) -> Result<(), String> {
    const DURATION_TOLERANCE_SECONDS: f64 = 1.0;

    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration,size,bit_rate:stream=codec_type,duration:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(60))
        .map_err(|error| format!("Could not validate {}: {error}", path.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "The clip was encoded, but ffprobe could not validate its metadata: {detail}"
        ));
    }

    let probe: DurationProbe = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not parse clipped output metadata: {error}"))?;
    let format = probe
        .format
        .as_ref()
        .ok_or_else(|| "The clipped output does not contain format metadata.".to_owned())?;
    let container_duration = format
        .duration
        .as_deref()
        .and_then(parse_duration_value)
        .ok_or_else(|| "The clipped output does not report a usable duration.".to_owned())?;
    if (container_duration - expected_duration).abs() > DURATION_TOLERANCE_SECONDS {
        return Err(format!(
            "The clip streams were encoded, but the container reports {:.3} seconds instead of {:.3}. The output was left in place for inspection.",
            container_duration, expected_duration
        ));
    }

    if let Some(stream_duration) = probe
        .streams
        .iter()
        .filter_map(duration_from_stream)
        .max_by(f64::total_cmp)
        && stream_duration > expected_duration + DURATION_TOLERANCE_SECONDS
    {
        return Err(format!(
            "An output stream reports {:.3} seconds for a {:.3}-second clip. The output was left in place for inspection.",
            stream_duration, expected_duration
        ));
    }

    Ok(())
}

fn sanitize_container_subtitles(
    arguments: &mut Vec<String>,
    input_path: &Path,
    container: OutputContainer,
) {
    if container == OutputContainer::Mkv {
        return;
    }

    let default_codec = container.default_subtitle_codec();
    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "-c:s" || arguments[index].starts_with("-c:s:") {
            if let Some(val) = arguments.get_mut(index + 1)
                && val == "copy"
            {
                *val = default_codec.to_owned();
            }
            index += 2;
        } else {
            index += 1;
        }
    }

    // Drop bitmap subtitle streams (e.g. PGS, VOBSUB) that cannot be packaged into MP4 or WebM
    if let Ok(subtitles) = probe_subtitle_streams(input_path) {
        for sub in subtitles {
            if sub.is_bitmap() {
                arguments.push("-map".to_owned());
                arguments.push(format!("-0:{}?", sub.index));
            }
        }
    }
}

#[derive(Deserialize)]
struct DurationProbe {
    #[serde(default)]
    format: Option<DurationProbeFormat>,
    #[serde(default)]
    streams: Vec<DurationProbeStream>,
}

#[derive(Deserialize)]
struct DurationProbeFormat {
    duration: Option<String>,
}

#[derive(Deserialize)]
struct DurationProbeStream {
    codec_type: Option<String>,
    duration: Option<String>,
    nb_frames: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[cfg(test)]
fn parse_duration_probe(json: &[u8]) -> Option<f64> {
    parse_progress_probe(json)?.duration_seconds
}

fn parse_progress_probe(json: &[u8]) -> Option<ProgressProbe> {
    let probe: DurationProbe = serde_json::from_slice(json).ok()?;
    let duration_seconds = probe
        .format
        .as_ref()
        .and_then(|format| format.duration.as_deref())
        .and_then(parse_duration_value)
        .or_else(|| {
            probe
                .streams
                .iter()
                .filter(|stream| stream.codec_type.as_deref() == Some("video"))
                .filter_map(duration_from_stream)
                .next()
        })
        .or_else(|| {
            probe
                .streams
                .iter()
                .filter_map(duration_from_stream)
                .max_by(f64::total_cmp)
        });
    let video_stream = probe
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"));
    let frame_rate = video_stream.and_then(frame_rate_from_stream);
    let total_frames = video_stream.and_then(|stream| {
        stream
            .nb_frames
            .as_deref()
            .and_then(parse_positive_integer)
            .or_else(|| statistic_frame_count(stream))
            .or_else(|| {
                duration_seconds
                    .zip(frame_rate)
                    .and_then(|(duration, rate)| {
                        let frames = (duration * rate).round();
                        (frames.is_finite() && frames > 0.0).then_some(frames as u64)
                    })
            })
    });

    Some(ProgressProbe {
        duration_seconds,
        total_frames,
        frame_rate,
    })
}

fn duration_from_stream(stream: &DurationProbeStream) -> Option<f64> {
    stream
        .duration
        .as_deref()
        .and_then(parse_duration_value)
        .or_else(|| {
            stream.tags.iter().find_map(|(key, value)| {
                (key.eq_ignore_ascii_case("DURATION")
                    || key.to_ascii_uppercase().starts_with("DURATION-"))
                .then(|| parse_duration_value(value))
                .flatten()
            })
        })
}

fn parse_duration_value(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .or_else(|| {
            parse_timecode(value).filter(|duration| duration.is_finite() && *duration > 0.0)
        })
}

fn frame_rate_from_stream(stream: &DurationProbeStream) -> Option<f64> {
    stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_frame_rate)
        .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_frame_rate))
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    let rate = if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator.parse::<f64>().ok()?;
        let denominator = denominator.parse::<f64>().ok()?;
        (denominator != 0.0).then_some(numerator / denominator)?
    } else {
        value.parse::<f64>().ok()?
    };
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

fn statistic_frame_count(stream: &DurationProbeStream) -> Option<u64> {
    stream.tags.iter().find_map(|(key, value)| {
        (key.eq_ignore_ascii_case("NUMBER_OF_FRAMES")
            || key.to_ascii_uppercase().starts_with("NUMBER_OF_FRAMES-"))
        .then(|| parse_positive_integer(value))
        .flatten()
    })
}

fn parse_positive_integer(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|value| *value > 0)
}

fn ffmpeg_command() -> Command {
    command_without_window("ffmpeg")
}

fn ffprobe_command() -> Command {
    command_without_window("ffprobe")
}

fn command_without_window(program: &str) -> Command {
    let mut command = Command::new(program);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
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

fn parse_timecode(value: &str) -> Option<f64> {
    let mut parts = value.split(':').rev();
    let seconds = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<f64>().ok()?;
    let hours = parts
        .next()
        .map(|part| part.parse::<f64>().ok())
        .flatten()
        .unwrap_or(0.0);
    Some(hours * 3_600.0 + minutes * 60.0 + seconds)
}

#[cfg(test)]
mod tests {
    use super::{
        EncodeJob, EncodingKind, ProgressFile, apply_output_metadata_policy, batch_output_path,
        calculate_target_video_bitrate, command_without_window, effective_clip_window, encode_job,
        estimated_output_audio_bitrate, last_argument_value, normalize_two_pass_stream_mapping,
        parse_duration_probe, parse_progress_fps, parse_progress_frame, parse_progress_probe,
        parse_progress_seconds, preview_output_path, progress_position, read_new_progress_records,
        retain_video_only_mapping, sanitize_container_subtitles,
        strip_video_rate_control_arguments,
    };
    use crate::model::{AudioStreamInfo, OutputContainer};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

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
            &arguments,
            Some(500_000),
            EncodingKind::Batch,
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
        assert_eq!(parse_duration_probe(probe), Some(1_435.017));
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
        let progress = parse_progress_probe(probe).expect("progress probe");
        assert_eq!(progress.total_frames, Some(34_406));
        assert!((progress.frame_rate.expect("frame rate") - 23.976).abs() < 0.001);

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
        assert!(!maps.contains(&"0:a?"));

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
        sanitize_container_subtitles(&mut arguments, Path::new("test.mkv"), OutputContainer::Mp4);
        assert_eq!(arguments, vec!["-c:v", "libx264", "-c:s", "mov_text"]);
    }
}
