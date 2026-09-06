//! Shared media value parsing and display conventions.
pub fn format_clip_time(seconds: f64) -> String {
    let total_milliseconds = (seconds.max(0.0) * 1_000.0).round() as u64;
    let hours = total_milliseconds / 3_600_000;
    let minutes = (total_milliseconds % 3_600_000) / 60_000;
    let whole_seconds = (total_milliseconds % 60_000) / 1_000;
    let milliseconds = total_milliseconds % 1_000;
    if milliseconds == 0 {
        format!("{hours:02}:{minutes:02}:{whole_seconds:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{whole_seconds:02}.{milliseconds:03}")
    }
}

pub fn parse_time(value: &str) -> Option<f64> {
    let mut numbers = [0.0; 3];
    let mut count = 0;
    for part in value.trim().split(':') {
        let slot = numbers.get_mut(count)?;
        *slot = part.parse::<f64>().ok()?;
        if !slot.is_finite() || *slot < 0.0 {
            return None;
        }
        count += 1;
    }
    let seconds = match &numbers[..count] {
        [seconds] => *seconds,
        [minutes, seconds] if *seconds < 60.0 => minutes * 60.0 + seconds,
        [hours, minutes, seconds] if *minutes < 60.0 && *seconds < 60.0 => {
            hours * 3_600.0 + minutes * 60.0 + seconds
        }
        _ => return None,
    };
    seconds.is_finite().then_some(seconds)
}

pub fn parse_frame_rate(value: &str) -> Option<f64> {
    let rate = if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator.parse::<f64>().ok()?;
        let denominator = denominator.parse::<f64>().ok()?;
        (denominator != 0.0).then_some(numerator / denominator)?
    } else {
        value.parse::<f64>().ok()?
    };
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

pub fn format_duration(seconds: f64) -> String {
    let total_seconds = seconds.round().max(0.0) as u64;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;

    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn format_bitrate(bits_per_second: u64) -> String {
    if bits_per_second >= 1_000_000 {
        format!("{:.2} Mbps", bits_per_second as f64 / 1_000_000.0)
    } else {
        format!("{:.0} kbps", bits_per_second as f64 / 1_000.0)
    }
}

pub fn format_file_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_frame_rate(frame_rate: f64) -> String {
    format!("{frame_rate:.3} FPS")
}

pub fn frame_rates_match(first: f64, second: f64) -> bool {
    (first - second).abs() < 0.001
}

pub fn format_media_time(seconds: f64) -> String {
    let seconds = seconds.max(0.0).round() as u64;
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}
