use crate::model::{
    AppModel, AudioStreamInfo, MediaInfo, SubtitleStreamInfo, VideoBitrate, VideoDimensions,
};
use crate::process::output_with_timeout;
use rfd::FileDialog;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct FilesController {
    media_info_receiver: Option<Receiver<Result<MediaInfo, String>>>,
}

impl FilesController {
    pub fn pick_folder(&self, current_folder: &Path) -> Option<PathBuf> {
        FileDialog::new()
            .set_directory(current_folder)
            .pick_folder()
    }

    pub fn pick_video_file(&self, current_folder: &Path) -> Option<PathBuf> {
        FileDialog::new()
            .set_directory(current_folder)
            .add_filter(
                "Video files",
                &[
                    "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "ts", "webm",
                    "wmv",
                ],
            )
            .pick_file()
    }

    pub fn select_video_file(&mut self, model: &mut AppModel, index: usize) {
        let Some(path) = model.video_files.get(index).map(|file| file.path.clone()) else {
            return;
        };

        model.selected_video_index = Some(index);
        model.selected_media_info = None;
        model.media_info_error = None;
        model.media_info_loading = true;

        let (sender, receiver) = mpsc::channel();
        self.media_info_receiver = Some(receiver);
        thread::spawn(move || {
            let _ = sender.send(probe_media_file(&path));
        });
    }

    pub fn poll_media_info(&mut self, model: &mut AppModel) {
        let result = match &self.media_info_receiver {
            Some(receiver) => receiver.try_recv(),
            None => return,
        };

        match result {
            Ok(Ok(info)) => {
                model.selected_media_info = Some(info);
                model.media_info_error = None;
                model.media_info_loading = false;
                self.media_info_receiver = None;
            }
            Ok(Err(error)) => {
                model.selected_media_info = None;
                model.media_info_error = Some(error);
                model.media_info_loading = false;
                self.media_info_receiver = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                model.selected_media_info = None;
                model.media_info_error =
                    Some("The media-inspection task ended unexpectedly.".to_owned());
                model.media_info_loading = false;
                self.media_info_receiver = None;
            }
        }
    }
}

fn probe_media_file(path: &Path) -> Result<MediaInfo, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration,bit_rate,size:stream=index,codec_type,codec_name,duration,bit_rate,channels,width,height,sample_aspect_ratio,avg_frame_rate,r_frame_rate,color_transfer,color_primaries:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(60)).map_err(|error| {
        format!("Could not run ffprobe. Ensure FFmpeg is installed and in PATH. ({error})")
    })?;

    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() {
            "ffprobe could not read the selected file.".to_owned()
        } else {
            format!("ffprobe could not read the selected file: {error}")
        });
    }

    let result: ProbeResult = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not read the ffprobe result: {error}"))?;

    let video_stream = result
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"));
    let media_duration = resolve_media_duration(&result.format, &result.streams);
    let mut audio_streams = result
        .streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("audio"))
        .map(|stream| {
            let bitrate = stream_audio_bitrate(stream);
            AudioStreamInfo {
                index: stream.index.unwrap_or_default(),
                language: stream_tag_value(&stream.tags, &["language"])
                    .map(str::to_owned)
                    .filter(|language| !language.is_empty()),
                codec: stream
                    .codec_name
                    .clone()
                    .unwrap_or_else(|| "Unknown codec".to_owned()),
                bitrate: bitrate.map(|(bits_per_second, _)| bits_per_second),
                bitrate_is_estimated: bitrate.is_some_and(|(_, estimated)| estimated),
                channels: stream.channels,
            }
        })
        .collect::<Vec<_>>();
    let has_known_video_bitrate = video_stream.and_then(stream_video_bitrate).is_some();
    if !has_known_video_bitrate
        && format_total_bitrate(&result.format, media_duration).is_some()
        && audio_streams.iter().any(|stream| stream.bitrate.is_none())
        && let Ok(packet_bitrates) = probe_audio_packet_bitrates(path)
    {
        for stream in &mut audio_streams {
            if stream.bitrate.is_none()
                && let Some(bitrate) = packet_bitrates.get(&stream.index)
            {
                stream.bitrate = Some(*bitrate);
                stream.bitrate_is_estimated = true;
            }
        }
    }
    let subtitle_streams = result
        .streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("subtitle"))
        .map(|stream| SubtitleStreamInfo {
            index: stream.index.unwrap_or_default(),
            language: stream_tag_value(&stream.tags, &["language"])
                .map(str::to_owned)
                .filter(|language| !language.is_empty()),
            codec: stream
                .codec_name
                .clone()
                .unwrap_or_else(|| "Unknown codec".to_owned()),
            title: stream_tag_value(&stream.tags, &["title"])
                .map(str::to_owned)
                .filter(|title| !title.is_empty()),
        })
        .collect::<Vec<_>>();

    Ok(MediaInfo {
        duration_seconds: media_duration,
        video_codec: video_stream.and_then(|stream| stream.codec_name.clone()),
        video_dimensions: video_stream.and_then(video_dimensions),
        video_frame_rate: video_stream.and_then(video_frame_rate),
        dynamic_range: video_stream.map(dynamic_range),
        video_bitrate: resolve_video_bitrate(
            video_stream.and_then(stream_video_bitrate),
            format_total_bitrate(&result.format, media_duration),
            &audio_streams,
            video_stream.is_some_and(uses_stream_bitrate_metadata),
        ),
        audio_streams,
        subtitle_streams,
    })
}

pub(crate) fn probe_audio_streams(path: &Path) -> Result<Vec<AudioStreamInfo>, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index,codec_name,channels,bit_rate:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(30)).map_err(|error| {
        format!("Could not run ffprobe: {error}")
    })?;

    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() {
            "ffprobe could not read audio streams.".to_owned()
        } else {
            error
        });
    }

    let result: ProbeResult = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not read audio stream metadata: {error}"))?;

    Ok(result
        .streams
        .iter()
        .map(|stream| {
            let bitrate = stream_audio_bitrate(stream);
            AudioStreamInfo {
                index: stream.index.unwrap_or_default(),
                language: stream_tag_value(&stream.tags, &["language"])
                    .map(str::to_owned)
                    .filter(|language| !language.is_empty()),
                codec: stream
                    .codec_name
                    .clone()
                    .unwrap_or_else(|| "Unknown codec".to_owned()),
                bitrate: bitrate.map(|(bits_per_second, _)| bits_per_second),
                bitrate_is_estimated: bitrate.is_some_and(|(_, estimated)| estimated),
                channels: stream.channels,
            }
        })
        .collect())
}

pub(crate) fn probe_subtitle_streams(path: &Path) -> Result<Vec<SubtitleStreamInfo>, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream=index,codec_name:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(30)).map_err(|error| {
        format!("Could not run ffprobe: {error}")
    })?;

    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() {
            "ffprobe could not read subtitle streams.".to_owned()
        } else {
            error
        });
    }

    let result: ProbeResult = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not read subtitle stream metadata: {error}"))?;

    Ok(result
        .streams
        .iter()
        .map(|stream| SubtitleStreamInfo {
            index: stream.index.unwrap_or_default(),
            language: stream_tag_value(&stream.tags, &["language"])
                .map(str::to_owned)
                .filter(|language| !language.is_empty()),
            codec: stream
                .codec_name
                .clone()
                .unwrap_or_else(|| "Unknown codec".to_owned()),
            title: stream_tag_value(&stream.tags, &["title"])
                .map(str::to_owned)
                .filter(|title| !title.is_empty()),
        })
        .collect())
}

pub(crate) fn probe_video_dimensions(path: &Path) -> Result<VideoDimensions, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,sample_aspect_ratio",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(30)).map_err(|error| {
        format!("Could not run ffprobe: {error}")
    })?;

    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() {
            "ffprobe could not read video stream.".to_owned()
        } else {
            error
        });
    }

    let result: ProbeResult = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not read video stream metadata: {error}"))?;

    result
        .streams
        .first()
        .and_then(video_dimensions)
        .ok_or_else(|| {
            "ffprobe did not find a video stream with usable dimensions in this file.".to_owned()
        })
}

fn probe_audio_packet_bitrates(path: &Path) -> Result<BTreeMap<usize, u64>, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-read_intervals",
            "%+5",
            "-select_streams",
            "a",
            "-show_entries",
            "packet=stream_index,size,duration_time",
            "-of",
            "json",
        ])
        .arg(path);
    let output = output_with_timeout(&mut command, Duration::from_secs(10))
        .map_err(|error| format!("Could not sample audio packets: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }

    let packets: PacketProbe = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Could not parse sampled audio packets: {error}"))?;
    Ok(audio_packet_bitrates(packets.packets))
}

fn audio_packet_bitrates(packets: Vec<ProbePacket>) -> BTreeMap<usize, u64> {
    let mut totals = BTreeMap::<usize, (u64, f64)>::new();
    for packet in packets {
        let Some(stream_index) = packet.stream_index else {
            continue;
        };
        let Some(size) = packet
            .size
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(duration) = packet
            .duration_time
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|duration| duration.is_finite() && *duration > 0.0)
        else {
            continue;
        };
        let total = totals.entry(stream_index).or_default();
        total.0 = total.0.saturating_add(size);
        total.1 += duration;
    }

    totals
        .into_iter()
        .filter_map(|(index, (bytes, duration))| {
            (bytes > 0 && duration > 0.0)
                .then_some((index, ((bytes as f64 * 8.0) / duration).round() as u64))
        })
        .collect()
}

fn ffprobe_command() -> Command {
    let mut command = Command::new("ffprobe");

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
}

fn resolve_video_bitrate(
    stream_bitrate: Option<VideoBitrate>,
    total_bitrate: Option<u64>,
    audio_streams: &[AudioStreamInfo],
    stream_uses_metadata: bool,
) -> Option<VideoBitrate> {
    let audio_bitrate = audio_streams
        .iter()
        .filter_map(|stream| stream.bitrate)
        .sum::<u64>();
    let container_estimate = total_bitrate
        .filter(|total_bitrate| *total_bitrate > audio_bitrate)
        .map(|total_bitrate| VideoBitrate {
            bits_per_second: total_bitrate - audio_bitrate,
            is_estimated: true,
        });

    match (stream_bitrate, container_estimate) {
        (Some(stream_bitrate), Some(container_estimate))
            if stream_uses_metadata
                && bitrate_difference_is_material(
                    stream_bitrate.bits_per_second,
                    container_estimate.bits_per_second,
                ) =>
        {
            Some(container_estimate)
        }
        (Some(stream_bitrate), _) => Some(stream_bitrate),
        (None, container_estimate) => container_estimate,
    }
}

fn format_total_bitrate(format: &ProbeFormat, media_duration: Option<f64>) -> Option<u64> {
    let size_based = || {
        let bytes = format.size.as_deref()?.parse::<u64>().ok()?;
        let duration = media_duration.or_else(|| {
            format
                .duration
                .as_deref()
                .and_then(|duration| duration.parse::<f64>().ok())
        })?;
        (bytes > 0 && duration.is_finite() && duration > 0.0)
            .then_some(((bytes as f64 * 8.0) / duration).round() as u64)
    };
    size_based().or_else(|| format.bit_rate.as_deref().and_then(parse_bitrate))
}

fn resolve_media_duration(format: &ProbeFormat, streams: &[ProbeStream]) -> Option<f64> {
    let format_duration = format
        .duration
        .as_deref()
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0);
    let primary_stream_duration = streams
        .iter()
        .filter(|stream| matches!(stream.codec_type.as_deref(), Some("video") | Some("audio")))
        .filter_map(stream_duration)
        .max_by(f64::total_cmp);

    match (format_duration, primary_stream_duration) {
        (Some(container), Some(primary))
            if container > primary + 0.5 && container > primary * 1.05 =>
        {
            Some(primary)
        }
        (Some(container), _) => Some(container),
        (None, primary) => primary,
    }
}

fn stream_duration(stream: &ProbeStream) -> Option<f64> {
    stream
        .duration
        .as_deref()
        .and_then(parse_tag_duration)
        .or_else(|| {
            stream_tag_value(&stream.tags, &["DURATION", "DURATION-eng"])
                .and_then(parse_tag_duration)
        })
}

fn uses_stream_bitrate_metadata(stream: &ProbeStream) -> bool {
    stream.bit_rate.is_none()
        && (stream_tag_value(&stream.tags, &["BPS", "BPS-eng"]).is_some()
            || (stream_tag_value(&stream.tags, &["NUMBER_OF_BYTES", "NUMBER_OF_BYTES-eng"])
                .is_some()
                && stream_tag_value(&stream.tags, &["DURATION", "DURATION-eng"]).is_some()))
}

fn bitrate_difference_is_material(first: u64, second: u64) -> bool {
    let larger = first.max(second) as f64;
    let smaller = first.min(second) as f64;
    larger > 0.0 && (larger - smaller) / larger > 0.25
}

fn stream_video_bitrate(stream: &ProbeStream) -> Option<VideoBitrate> {
    if let Some(bits_per_second) = stream.bit_rate.as_deref().and_then(parse_bitrate) {
        return Some(VideoBitrate {
            bits_per_second,
            is_estimated: false,
        });
    }

    if let Some(bits_per_second) =
        stream_tag_value(&stream.tags, &["BPS", "BPS-eng"]).and_then(parse_bitrate)
    {
        return Some(VideoBitrate {
            bits_per_second,
            is_estimated: false,
        });
    }

    let bytes = stream_tag_value(&stream.tags, &["NUMBER_OF_BYTES", "NUMBER_OF_BYTES-eng"])
        .and_then(|value| value.parse::<u64>().ok())?;
    let duration_seconds = stream_tag_value(&stream.tags, &["DURATION", "DURATION-eng"])
        .and_then(parse_tag_duration)?;
    let bits_per_second = ((bytes as f64 * 8.0) / duration_seconds) as u64;

    Some(VideoBitrate {
        bits_per_second,
        is_estimated: true,
    })
}

fn stream_audio_bitrate(stream: &ProbeStream) -> Option<(u64, bool)> {
    if let Some(bits_per_second) = stream.bit_rate.as_deref().and_then(parse_bitrate) {
        return Some((bits_per_second, false));
    }

    if let Some(bits_per_second) =
        stream_tag_value(&stream.tags, &["BPS", "BPS-eng"]).and_then(parse_bitrate)
    {
        return Some((bits_per_second, false));
    }

    stream_audio_bitrate_from_bytes(stream).map(|bits_per_second| (bits_per_second, true))
}

fn stream_audio_bitrate_from_bytes(stream: &ProbeStream) -> Option<u64> {
    let bytes = stream_tag_value(&stream.tags, &["NUMBER_OF_BYTES", "NUMBER_OF_BYTES-eng"])
        .and_then(|value| value.parse::<u64>().ok())?;
    let duration_seconds = stream_tag_value(&stream.tags, &["DURATION", "DURATION-eng"])
        .and_then(parse_tag_duration)?;
    Some(((bytes as f64 * 8.0) / duration_seconds) as u64)
}

fn dynamic_range(stream: &ProbeStream) -> String {
    match stream.color_transfer.as_deref() {
        Some("smpte2084") => "HDR (PQ)".to_owned(),
        Some("arib-std-b67") => "HDR (HLG)".to_owned(),
        _ if stream.color_primaries.as_deref() == Some("bt2020") => "HDR (BT.2020)".to_owned(),
        _ => "SDR".to_owned(),
    }
}

fn video_dimensions(stream: &ProbeStream) -> Option<VideoDimensions> {
    let width = stream.width?;
    let height = stream.height?;
    (width > 0 && height > 0).then(|| VideoDimensions {
        width,
        height,
        display_aspect_ratio: width as f64 / height as f64 * sample_aspect_ratio(stream),
    })
}

fn video_frame_rate(stream: &ProbeStream) -> Option<f64> {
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

fn sample_aspect_ratio(stream: &ProbeStream) -> f64 {
    let Some(value) = stream.sample_aspect_ratio.as_deref() else {
        return 1.0;
    };
    let Some((numerator, denominator)) = value.split_once(':') else {
        return 1.0;
    };
    let Some(numerator) = numerator.parse::<f64>().ok() else {
        return 1.0;
    };
    let Some(denominator) = denominator.parse::<f64>().ok() else {
        return 1.0;
    };
    if numerator > 0.0 && denominator > 0.0 {
        numerator / denominator
    } else {
        1.0
    }
}

fn stream_tag_value<'a>(tags: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    tags.iter()
        .find(|(key, _)| {
            keys.iter()
                .any(|candidate| key.eq_ignore_ascii_case(candidate))
        })
        .map(|(_, value)| value.as_str())
}

fn parse_tag_duration(value: &str) -> Option<f64> {
    if let Ok(seconds) = value.parse::<f64>() {
        return (seconds > 0.0).then_some(seconds);
    }

    let mut parts = value.split(':').rev();
    let seconds = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let hours = parts
        .next()
        .map(|value| value.parse::<u64>().ok())
        .flatten()
        .unwrap_or(0);
    (seconds >= 0.0).then_some(hours as f64 * 3_600.0 + minutes as f64 * 60.0 + seconds)
}

fn parse_bitrate(value: &str) -> Option<u64> {
    value.parse().ok()
}

#[derive(Deserialize)]
struct ProbeResult {
    #[serde(default)]
    format: ProbeFormat,
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Default, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    size: Option<String>,
}

#[derive(Deserialize)]
struct ProbeStream {
    index: Option<usize>,
    codec_type: Option<String>,
    codec_name: Option<String>,
    duration: Option<String>,
    bit_rate: Option<String>,
    channels: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
    sample_aspect_ratio: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct PacketProbe {
    #[serde(default)]
    packets: Vec<ProbePacket>,
}

#[derive(Deserialize)]
struct ProbePacket {
    stream_index: Option<usize>,
    size: Option<String>,
    duration_time: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        ProbeFormat, ProbePacket, ProbeResult, ProbeStream, audio_packet_bitrates,
        format_total_bitrate, parse_frame_rate, resolve_media_duration, resolve_video_bitrate,
        stream_audio_bitrate, stream_video_bitrate,
    };
    use crate::model::{AudioStreamInfo, VideoBitrate};
    use std::collections::BTreeMap;

    #[test]
    fn estimates_missing_video_bitrate_from_total_bitrate() {
        let audio_streams = vec![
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
                language: Some("eng".to_owned()),
                codec: "ac3".to_owned(),
                bitrate: Some(384_000),
                bitrate_is_estimated: false,
                channels: Some(6),
            },
        ];

        let bitrate = resolve_video_bitrate(None, Some(5_000_000), &audio_streams, false)
            .expect("total bitrate should produce an estimate");

        assert_eq!(bitrate.bits_per_second, 4_424_000);
        assert!(bitrate.is_estimated);
    }

    #[test]
    fn keeps_the_stream_bitrate_when_available() {
        let bitrate = resolve_video_bitrate(
            Some(VideoBitrate {
                bits_per_second: 4_500_000,
                is_estimated: false,
            }),
            Some(5_000_000),
            &[],
            false,
        )
        .expect("stream bitrate should be used");

        assert_eq!(bitrate.bits_per_second, 4_500_000);
        assert!(!bitrate.is_estimated);
    }

    #[test]
    fn ignores_stale_bps_metadata_when_the_container_rate_disagrees() {
        let bitrate = resolve_video_bitrate(
            Some(VideoBitrate {
                bits_per_second: 7_960_000,
                is_estimated: false,
            }),
            Some(2_372_000),
            &[AudioStreamInfo {
                index: 1,
                language: Some("jpn".to_owned()),
                codec: "aac".to_owned(),
                bitrate: Some(224_000),
                bitrate_is_estimated: false,
                channels: Some(2),
            }],
            true,
        )
        .expect("container rate should produce an estimate");

        assert_eq!(bitrate.bits_per_second, 2_148_000);
        assert!(bitrate.is_estimated);
    }

    #[test]
    fn reads_video_bitrate_from_bps_stream_metadata() {
        let stream = ProbeStream {
            index: Some(1),
            codec_type: Some("video".to_owned()),
            codec_name: Some("h264".to_owned()),
            duration: None,
            bit_rate: None,
            channels: None,
            width: None,
            height: None,
            sample_aspect_ratio: None,
            avg_frame_rate: None,
            r_frame_rate: None,
            color_transfer: None,
            color_primaries: None,
            tags: BTreeMap::from([("BPS-eng".to_owned(), "10509649".to_owned())]),
        };

        let bitrate = stream_video_bitrate(&stream).expect("BPS metadata should be used");

        assert_eq!(bitrate.bits_per_second, 10_509_649);
        assert!(!bitrate.is_estimated);
    }

    #[test]
    fn calculates_video_bitrate_from_stream_bytes_and_duration() {
        let stream = ProbeStream {
            index: Some(1),
            codec_type: Some("video".to_owned()),
            codec_name: Some("h264".to_owned()),
            duration: None,
            bit_rate: None,
            channels: None,
            width: None,
            height: None,
            sample_aspect_ratio: None,
            avg_frame_rate: None,
            r_frame_rate: None,
            color_transfer: None,
            color_primaries: None,
            tags: BTreeMap::from([
                ("NUMBER_OF_BYTES-eng".to_owned(), "3334759191".to_owned()),
                ("DURATION-eng".to_owned(), "00:42:18.436000000".to_owned()),
            ]),
        };

        let bitrate = stream_video_bitrate(&stream).expect("bytes and duration should be used");

        assert_eq!(bitrate.bits_per_second, 10_509_649);
        assert!(bitrate.is_estimated);
    }

    #[test]
    fn reads_dts_hd_ma_bitrate_from_matroska_bps_metadata() {
        let stream = ProbeStream {
            index: Some(1),
            codec_type: Some("audio".to_owned()),
            codec_name: Some("dts".to_owned()),
            duration: None,
            bit_rate: None,
            channels: Some(6),
            width: None,
            height: None,
            sample_aspect_ratio: None,
            avg_frame_rate: None,
            r_frame_rate: None,
            color_transfer: None,
            color_primaries: None,
            tags: BTreeMap::from([
                ("BPS".to_owned(), "1950789".to_owned()),
                ("DURATION-eng".to_owned(), "02:00:12.214000000".to_owned()),
                ("NUMBER_OF_BYTES".to_owned(), "1758689364".to_owned()),
            ]),
        };

        assert_eq!(stream_audio_bitrate(&stream), Some((1_950_789, false)));
    }

    #[test]
    fn estimates_webm_audio_bitrate_from_sampled_packets() {
        let bitrates = audio_packet_bitrates(vec![
            ProbePacket {
                stream_index: Some(1),
                size: Some("300".to_owned()),
                duration_time: Some("0.020".to_owned()),
            },
            ProbePacket {
                stream_index: Some(1),
                size: Some("340".to_owned()),
                duration_time: Some("0.020".to_owned()),
            },
        ]);

        assert_eq!(bitrates.get(&1), Some(&128_000));
    }

    #[test]
    fn estimates_container_bitrate_from_size_when_webm_omits_it() {
        let format = ProbeFormat {
            duration: Some("10.0".to_owned()),
            bit_rate: None,
            size: Some("2500000".to_owned()),
        };

        assert_eq!(format_total_bitrate(&format, Some(10.0)), Some(2_000_000));
    }

    #[test]
    fn ignores_subtitle_extended_container_duration_for_clips() {
        let result: ProbeResult = serde_json::from_str(
            r#"{
                "format": {"duration":"1375.2","size":"7979169","bit_rate":"46417"},
                "streams": [
                    {"codec_type":"video","tags":{"DURATION":"00:00:30.030000000"}},
                    {"codec_type":"audio","tags":{"DURATION":"00:00:30.008000000"}},
                    {"codec_type":"subtitle","duration":"1375.2","tags":{"DURATION":"00:22:55.200000000"}}
                ]
            }"#,
        )
        .expect("probe fixture");

        let duration = resolve_media_duration(&result.format, &result.streams)
            .expect("primary stream duration");
        assert!((duration - 30.03).abs() < 0.001);
        assert!(
            format_total_bitrate(&result.format, Some(duration)).expect("size bitrate") > 2_000_000
        );
    }

    #[test]
    fn detects_fractional_video_frame_rate() {
        let frame_rate = parse_frame_rate("24000/1001").expect("frame rate");
        assert!((frame_rate - 23.976).abs() < 0.001);
    }

    #[test]
    fn verifies_fast_nas_probe() {
        let path = std::path::Path::new(r"\\TRUENAS\media\movies\Inglourious Basterds 2009\Inglourious.Basterds.2009.BluRay.1080p.DTS-HDMA.AVC.mkv");
        if !path.exists() {
            return;
        }
        let start = std::time::Instant::now();
        let audio = super::probe_audio_streams(path).expect("audio streams");
        let audio_time = start.elapsed();
        let start2 = std::time::Instant::now();
        let subs = super::probe_subtitle_streams(path).expect("subtitle streams");
        let subs_time = start2.elapsed();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].codec, "dts");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].codec, "hdmv_pgs_subtitle");
        assert!(audio_time.as_secs() < 3);
        assert!(subs_time.as_secs() < 3);
    }
}
