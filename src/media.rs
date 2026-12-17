//! Shared media inspection for every tab and the encoder.
use crate::media_values::{parse_frame_rate, parse_time};
use crate::model::{AudioStreamInfo, MediaInfo, SubtitleStreamInfo, VideoBitrate, VideoDimensions};
use crate::process::{CancellationToken, command_without_window, output_with_timeout};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug)]
pub struct MediaInspection {
    pub info: MediaInfo,
    /// Input video ordinals, as used by FFmpeg's 0:v:N stream specifier.
    pub attached_pictures: Vec<usize>,
    pub total_frames: Option<u64>,
    pub container_duration: Option<f64>,
    pub max_stream_duration: Option<f64>,
    source_video_bitrate: Option<VideoBitrate>,
    total_bitrate: Option<u64>,
    bitrate_from_tags: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
}
struct CacheEntry {
    stamp: FileStamp,
    result: Arc<Mutex<Option<Arc<MediaInspection>>>>,
}
#[derive(Default)]
struct InspectionCache(Mutex<BTreeMap<PathBuf, CacheEntry>>);

impl InspectionCache {
    fn inspect(
        &self,
        path: &Path,
        cancel: &CancellationToken,
        probe: impl FnOnce() -> Result<MediaInspection, String>,
    ) -> Result<Arc<MediaInspection>, String> {
        cancel.check().map_err(|error| error.to_string())?;
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("Could not inspect {}: {error}", path.display()))?;
        let stamp = FileStamp {
            size: metadata.len(),
            modified: metadata.modified().ok(),
        };
        let slot = {
            let mut cache = self.0.lock().map_err(|_| "Media cache lock failed.")?;
            if cache.get(path).is_some_and(|entry| entry.stamp != stamp) {
                cache.remove(path);
            }
            // Bound retained metadata; do not evict entries currently being inspected.
            if !cache.contains_key(path) && cache.len() >= 256 {
                let removable = cache
                    .iter()
                    .find(|(_, entry)| Arc::strong_count(&entry.result) == 1)
                    .map(|(path, _)| path.clone());
                if let Some(path) = removable {
                    cache.remove(&path);
                }
            }
            cache
                .entry(path.to_path_buf())
                .or_insert_with(|| CacheEntry {
                    stamp,
                    result: Arc::new(Mutex::new(None)),
                })
                .result
                .clone()
        };
        let mut result = loop {
            cancel.check().map_err(|error| error.to_string())?;
            match slot.try_lock() {
                Ok(result) => break result,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err("Media inspection lock failed.".to_owned());
                }
            }
        };
        if let Some(info) = &*result {
            return Ok(info.clone());
        }
        let info = Arc::new(probe()?);
        cancel.check().map_err(|error| error.to_string())?;
        *result = Some(info.clone());
        Ok(info)
    }
}

#[cfg(test)]
pub fn inspect(path: &Path) -> Result<Arc<MediaInspection>, String> {
    inspect_cancellable(path, &CancellationToken::default())
}

pub fn inspect_cancellable(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<Arc<MediaInspection>, String> {
    static CACHE: OnceLock<InspectionCache> = OnceLock::new();
    CACHE
        .get_or_init(InspectionCache::default)
        .inspect(path, cancel, || inspect_uncached(path, cancel))
}

/// Packet sampling is only requested by file details and target-size budgeting.
/// Basic tab scans can finish without waiting for this optional enrichment.
pub fn inspect_with_bitrates(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<Arc<MediaInspection>, String> {
    let basic = inspect_cancellable(path, cancel)?;
    if basic
        .info
        .audio_streams
        .iter()
        .all(|stream| stream.bitrate.is_some())
    {
        return Ok(basic);
    }
    static DETAILS: OnceLock<InspectionCache> = OnceLock::new();
    DETAILS
        .get_or_init(InspectionCache::default)
        .inspect(path, cancel, || {
            let mut detailed = (*basic).clone();
            if let Ok(packet_bitrates) = probe_audio_packet_bitrates(path, cancel) {
                for stream in &mut detailed.info.audio_streams {
                    if stream.bitrate.is_none()
                        && let Some(bitrate) = packet_bitrates.get(&stream.index)
                    {
                        stream.bitrate = Some(*bitrate);
                        stream.bitrate_is_estimated = true;
                    }
                }
                detailed.info.video_bitrate = resolve_video_bitrate(
                    detailed.source_video_bitrate.clone(),
                    detailed.total_bitrate,
                    &detailed.info.audio_streams,
                    detailed.bitrate_from_tags,
                );
            }
            cancel.check().map_err(|error| error.to_string())?;
            Ok(detailed)
        })
}

pub fn validate_clipped_output(
    path: &Path,
    expected_duration: f64,
    cancel: &CancellationToken,
) -> Result<(), String> {
    // Outputs must be freshly inspected, never read from the source cache.
    let inspection = inspect_uncached(path, cancel)?;
    let duration = inspection
        .container_duration
        .ok_or("The clipped output does not report a usable duration.")?;
    if (duration - expected_duration).abs() > 1.0
        || inspection
            .max_stream_duration
            .is_some_and(|value| value > expected_duration + 1.0)
    {
        return Err(format!(
            "The clip was encoded, but its metadata does not match the expected {expected_duration:.3} seconds. The output was left in place for inspection."
        ));
    }
    Ok(())
}

fn parse_positive_integer(value: &str) -> Option<u64> {
    value.parse().ok().filter(|value| *value > 0)
}

fn inspect_uncached(path: &Path, cancel: &CancellationToken) -> Result<MediaInspection, String> {
    let mut command = ffprobe_command();
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration,bit_rate,size:stream=index,codec_type,codec_name,duration,nb_frames,bit_rate,channels,width,height,sample_aspect_ratio,avg_frame_rate,r_frame_rate,color_transfer,color_primaries:stream_disposition=attached_pic:stream_side_data=rotation:stream_tags",
            "-of",
            "json",
        ])
        .arg(path);
    let output =
        output_with_timeout(&mut command, Duration::from_secs(60), cancel).map_err(|error| {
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

    build_inspection(result, cancel)
}

fn build_inspection(
    result: ProbeResult,
    cancel: &CancellationToken,
) -> Result<MediaInspection, String> {
    let videos = result
        .streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("video"));
    let video_stream = videos.clone().find(|stream| !stream.is_attached_picture());
    let attached_pictures = videos
        .enumerate()
        .filter_map(|(ordinal, stream)| stream.is_attached_picture().then_some(ordinal))
        .collect();
    let media_duration = resolve_media_duration(&result.format, &result.streams);
    let audio_streams = result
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

    cancel.check().map_err(|error| error.to_string())?;
    let frame_rate = video_stream.and_then(video_frame_rate);
    let total_frames = video_stream.and_then(|stream| {
        stream
            .nb_frames
            .as_deref()
            .and_then(parse_positive_integer)
            .or_else(|| {
                stream_tag_value(&stream.tags, &["NUMBER_OF_FRAMES", "NUMBER_OF_FRAMES-eng"])
                    .and_then(parse_positive_integer)
            })
            .or_else(|| {
                media_duration
                    .zip(frame_rate)
                    .map(|(duration, rate)| (duration * rate).round() as u64)
                    .filter(|frames| *frames > 0)
            })
    });
    Ok(MediaInspection {
        attached_pictures,
        source_video_bitrate: video_stream.and_then(stream_video_bitrate),
        total_bitrate: format_total_bitrate(&result.format, media_duration),
        bitrate_from_tags: video_stream.is_some_and(uses_stream_bitrate_metadata),
        total_frames,
        container_duration: result
            .format
            .duration
            .as_deref()
            .and_then(parse_tag_duration),
        max_stream_duration: result
            .streams
            .iter()
            .filter(|stream| !stream.is_attached_picture())
            .filter_map(stream_duration)
            .max_by(f64::total_cmp),
        info: MediaInfo {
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
        },
    })
}

fn probe_audio_packet_bitrates(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<BTreeMap<usize, u64>, String> {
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
    let output = output_with_timeout(&mut command, Duration::from_secs(10), cancel)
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
    command_without_window("ffprobe")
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
        .filter(|stream| !stream.is_attached_picture())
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

fn stream_rotation(stream: &ProbeStream) -> Option<i32> {
    stream
        .side_data_list
        .iter()
        .find_map(|entry| entry.rotation.map(|degrees| degrees.round() as i32))
        .or_else(|| {
            stream_tag_value(&stream.tags, &["rotate"]).and_then(|value| value.parse::<i32>().ok())
        })
}

fn video_dimensions(stream: &ProbeStream) -> Option<VideoDimensions> {
    let width = stream.width?;
    let height = stream.height?;
    if width == 0 || height == 0 {
        return None;
    }
    let sar = sample_aspect_ratio(stream);
    let rotated_quarter_turn = stream_rotation(stream).is_some_and(|deg| deg.abs() % 180 == 90);
    let (display_width, display_height, display_sar) = if rotated_quarter_turn {
        (height, width, if sar > 0.0 { 1.0 / sar } else { 1.0 })
    } else {
        (width, height, sar)
    };
    Some(VideoDimensions {
        width: display_width,
        height: display_height,
        display_aspect_ratio: display_width as f64 / display_height as f64 * display_sar,
    })
}

fn video_frame_rate(stream: &ProbeStream) -> Option<f64> {
    stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_frame_rate)
        .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_frame_rate))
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
struct ProbeSideData {
    rotation: Option<f64>,
}

#[derive(Default, Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Deserialize)]
struct ProbeStream {
    #[serde(default)]
    disposition: ProbeDisposition,
    nb_frames: Option<String>,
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
    side_data_list: Vec<ProbeSideData>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

impl ProbeStream {
    fn is_attached_picture(&self) -> bool {
        self.disposition.attached_pic != 0
    }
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
            disposition: Default::default(),
            nb_frames: None,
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
            side_data_list: Vec::new(),
            tags: BTreeMap::from([("BPS-eng".to_owned(), "10509649".to_owned())]),
        };

        let bitrate = stream_video_bitrate(&stream).expect("BPS metadata should be used");

        assert_eq!(bitrate.bits_per_second, 10_509_649);
        assert!(!bitrate.is_estimated);
    }

    #[test]
    fn calculates_video_bitrate_from_stream_bytes_and_duration() {
        let stream = ProbeStream {
            disposition: Default::default(),
            nb_frames: None,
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
            side_data_list: Vec::new(),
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
            disposition: Default::default(),
            nb_frames: None,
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
            side_data_list: Vec::new(),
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
    fn swaps_video_dimensions_for_90_degree_phone_rotation() {
        for (rotation_json, expected) in [
            (r#"[{"rotation":-90}]"#, (1080, 1920)),
            (r#"[{"rotation":90}]"#, (1080, 1920)),
            (r#"[{"rotation":180}]"#, (1920, 1080)),
            (r#"[{"rotation":0}]"#, (1920, 1080)),
        ] {
            let result: ProbeResult = serde_json::from_str(&format!(
                r#"{{
                    "streams": [{{
                        "codec_type": "video",
                        "width": 1920,
                        "height": 1080,
                        "side_data_list": {rotation_json}
                    }}]
                }}"#
            ))
            .expect("probe fixture");
            let dims = super::video_dimensions(&result.streams[0]).expect("dimensions");
            assert_eq!((dims.width, dims.height), expected, "{rotation_json}");
        }
    }

    #[test]
    #[ignore = "requires the configured NAS media fixture"]
    fn verifies_fast_nas_probe() {
        let path = std::path::Path::new(
            r"\\TRUENAS\media\movies\Inglourious Basterds 2009\Inglourious.Basterds.2009.BluRay.1080p.DTS-HDMA.AVC.mkv",
        );
        if !path.exists() {
            return;
        }
        let start = std::time::Instant::now();
        let audio = super::inspect(path)
            .map(|info| info.info.audio_streams.clone())
            .expect("audio streams");
        let audio_time = start.elapsed();
        let start2 = std::time::Instant::now();
        let subs = super::inspect(path)
            .map(|info| info.info.subtitle_streams.clone())
            .expect("subtitle streams");
        let subs_time = start2.elapsed();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].codec, "dts");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].codec, "hdmv_pgs_subtitle");
        assert!(audio_time.as_secs() < 3);
        assert!(subs_time.as_secs() < 3);
    }
}

pub fn matching_subtitle_tracks(first: &SubtitleStreamInfo, second: &SubtitleStreamInfo) -> bool {
    first.codec.eq_ignore_ascii_case(&second.codec)
        && optional_text_matches(&first.language, &second.language)
        && optional_text_matches(&first.title, &second.title)
}

fn optional_text_matches(first: &Option<String>, second: &Option<String>) -> bool {
    match (first.as_deref(), second.as_deref()) {
        (Some(first), Some(second)) => first.eq_ignore_ascii_case(second),
        (None, None) => true,
        _ => false,
    }
}

/// Resolve semantic track identities to this file's positions, consuming each match once.
pub fn resolve_audio_tracks(
    reference: &[AudioStreamInfo],
    actual: &[AudioStreamInfo],
) -> Result<Vec<usize>, String> {
    resolve_tracks(reference, actual, matching_audio_tracks)
}

pub fn matching_audio_tracks(a: &AudioStreamInfo, b: &AudioStreamInfo) -> bool {
    a.codec.eq_ignore_ascii_case(&b.codec)
        && optional_text_matches(&a.language, &b.language)
        && a.channels == b.channels
}
pub fn resolve_subtitle_tracks(
    reference: &[SubtitleStreamInfo],
    actual: &[SubtitleStreamInfo],
) -> Result<Vec<usize>, String> {
    resolve_tracks(reference, actual, matching_subtitle_tracks)
}
fn resolve_tracks<T>(
    reference: &[T],
    actual: &[T],
    matches: impl Fn(&T, &T) -> bool,
) -> Result<Vec<usize>, String> {
    let mut used = vec![false; actual.len()];
    reference.iter().map(|wanted| {
        let index = actual.iter().enumerate().position(|(index, track)| !used[index] && matches(wanted, track))
            .ok_or_else(|| "A selected track could not be matched in this input. Refresh the folder and inspect its tracks.".to_owned())?;
        used[index] = true;
        Ok(index)
    }).collect()
}

#[cfg(test)]
pub(crate) fn parse_inspection_fixture(json: &[u8]) -> MediaInspection {
    let result = serde_json::from_slice(json).expect("probe fixture");
    build_inspection(result, &CancellationToken::default()).expect("inspection")
}

#[cfg(test)]
mod service_tests {
    use super::*;
    use crate::test_support::TestDirectory;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn shares_concurrent_inspections_and_invalidates_changed_files() {
        let directory = TestDirectory::new();
        let path = directory.path().join("source.mkv");
        std::fs::write(&path, b"original").unwrap();
        let cache = InspectionCache::default();
        let probes = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        cache
                            .inspect(&path, &CancellationToken::default(), || {
                                probes.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(30));
                                Ok(parse_inspection_fixture(
                                    br#"{"format":{"duration":"12"},"streams":[]}"#,
                                ))
                            })
                            .unwrap()
                    })
                })
                .collect();
            let results: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect();
            assert!(
                results
                    .iter()
                    .all(|result| Arc::ptr_eq(result, &results[0]))
            );
        });
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        std::fs::write(&path, b"changed file size").unwrap();
        let changed = cache
            .inspect(&path, &CancellationToken::default(), || {
                probes.fetch_add(1, Ordering::SeqCst);
                Ok(parse_inspection_fixture(
                    br#"{"format":{"duration":"24"},"streams":[]}"#,
                ))
            })
            .unwrap();
        assert_eq!(changed.info.duration_seconds, Some(24.0));
        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_inspection_can_be_retried() {
        let directory = TestDirectory::new();
        let path = directory.path().join("source.mkv");
        std::fs::write(&path, b"fixture").unwrap();
        let cache = InspectionCache::default();
        assert!(
            cache
                .inspect(&path, &CancellationToken::default(), || Err(
                    "probe failed".to_owned()
                ))
                .is_err()
        );
        assert!(
            cache
                .inspect(&path, &CancellationToken::default(), || Ok(
                    parse_inspection_fixture(br#"{"streams":[]}"#)
                ))
                .is_ok()
        );
    }

    #[test]
    fn cancelled_waiter_does_not_cancel_a_shared_inspection() {
        let directory = TestDirectory::new();
        let path = directory.path().join("source.mkv");
        std::fs::write(&path, b"fixture").unwrap();
        let cache = InspectionCache::default();
        let (started, ready) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let cancel = CancellationToken::default();
        std::thread::scope(|scope| {
            let original = scope.spawn(|| {
                cache.inspect(&path, &CancellationToken::default(), move || {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(parse_inspection_fixture(br#"{"streams":[]}"#))
                })
            });
            ready.recv().unwrap();
            let waiter = scope.spawn(|| {
                cache.inspect(&path, &cancel, || {
                    panic!("must share the pending inspection")
                })
            });
            cancel.cancel();
            assert!(waiter.join().unwrap().is_err());
            release.send(()).unwrap();
            assert!(original.join().unwrap().is_ok());
        });
    }

    #[test]
    fn cover_art_does_not_set_the_snip_dimensions_or_duration() {
        let inspection = super::parse_inspection_fixture(
            br#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"mjpeg","width":376,"height":538,
             "duration":"100","disposition":{"attached_pic":1}},
            {"index":1,"codec_type":"audio","codec_name":"ac3","duration":"10"},
            {"index":2,"codec_type":"video","codec_name":"mpeg2video","width":720,"height":480,
             "avg_frame_rate":"30/1","duration":"10"},
            {"index":3,"codec_type":"video","codec_name":"png","disposition":{"attached_pic":1}}
        ]}"#,
        );
        assert_eq!(inspection.attached_pictures, [0, 2]);
        let dimensions = inspection.info.video_dimensions.unwrap();
        assert_eq!((dimensions.width, dimensions.height), (720, 480));
        assert_eq!(inspection.info.duration_seconds, Some(10.0));
        assert_eq!(inspection.total_frames, Some(300));
    }

    #[test]
    fn encoder_and_details_share_primary_stream_duration() {
        let inspection = parse_inspection_fixture(
            br#"{
            "format":{"duration":"100"},
            "streams":[
                {"codec_type":"video","duration":"10","avg_frame_rate":"24/1"},
                {"codec_type":"subtitle","duration":"100"}
            ]
        }"#,
        );
        assert_eq!(inspection.info.duration_seconds, Some(10.0));
        assert_eq!(inspection.total_frames, Some(240));
        assert_eq!(inspection.container_duration, Some(100.0));
    }
}

fn parse_tag_duration(value: &str) -> Option<f64> {
    parse_time(value).filter(|seconds| *seconds > 0.0)
}
