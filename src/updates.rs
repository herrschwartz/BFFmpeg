use crate::process::{CancellationToken, command_without_window, output_with_timeout};
use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const GYAN: &str = "https://www.gyan.dev/ffmpeg/builds/";
const UPSTREAM: &str = "https://ffmpeg.org/download.html";

#[derive(Clone, Copy)]
pub enum Source {
    Windows,
    Linux,
}

pub const SOURCE: Source = if cfg!(windows) {
    Source::Windows
} else {
    Source::Linux
};

impl Source {
    pub fn link(self, latest: &str) -> (&'static str, &'static str, String) {
        match self {
            Self::Windows => (
                "Update available",
                GYAN,
                format!("FFmpeg {latest} · Open Gyan’s Windows builds"),
            ),
            Self::Linux => (
                "New upstream release",
                "https://ffmpeg.org/download.html#build-linux",
                format!(
                    "FFmpeg {latest} · Open Linux packages and builds. Your distribution may offer a different version."
                ),
            ),
        }
    }

    fn installed(self, text: &str) -> Option<Version> {
        match self {
            Self::Windows => Version::parse(
                text.strip_suffix("-full_build-www.gyan.dev")
                    .or_else(|| text.strip_suffix("-essentials_build-www.gyan.dev"))
                    .or_else(|| text.strip_suffix("-full_build-shared-www.gyan.dev"))
                    .unwrap_or(text),
            ),
            Self::Linux => {
                // Ignore package epochs and distribution revisions, e.g. 7:5.1.6-0+deb12u1.
                let text = text.split_once(':').map_or(text, |(_, version)| version);
                let text = text.strip_prefix('n').unwrap_or(text);
                if text.contains("git") || text.contains("-rc") || text.contains("-dev") {
                    return None;
                }
                let version = Version::parse(text.split(['-', '+', '~']).next()?)?;
                matches!(version, Version::Release(..)).then_some(version)
            }
        }
    }

    fn latest(self, body: &str) -> Option<String> {
        match self {
            Self::Windows => Some(body.trim().to_owned()),
            Self::Linux => {
                // Use the featured source archive, ignoring signatures and older branches.
                let (_, rest) = body.split_once("href=\"https://ffmpeg.org/releases/ffmpeg-")?;
                let version = rest.split_once('"')?.0.strip_suffix(".tar.xz")?;
                matches!(Version::parse(version), Some(Version::Release(..)))
                    .then(|| version.to_owned())
            }
        }
    }

    fn fetch(self, current: Version, cancel: &CancellationToken) -> Option<String> {
        let (url, limit) = match self {
            Self::Windows => (format!("{GYAN}{}", current.channel()), "1024"),
            Self::Linux => (UPSTREAM.to_owned(), "262144"),
        };
        let output = output_with_timeout(
            command_without_window("curl").args([
                "-q",
                "--fail",
                "--silent",
                "--location",
                "--proto",
                "=https",
                "--max-time",
                "8",
                "--max-filesize",
                limit,
                &url,
            ]),
            Duration::from_secs(10),
            cancel,
        )
        .ok()?;
        if !output.status.success() {
            return None;
        }
        self.latest(std::str::from_utf8(&output.stdout).ok()?)
    }
}
const DAY: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Version {
    Git(u32, u32, u32),
    Release(u32, u32, u32),
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        if let Some((date, hash)) = text.split_once("-git-") {
            if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let mut parts = date.split('-');
            let year = parts.next()?.parse().ok()?;
            let month = parts.next()?.parse().ok()?;
            let day = parts.next()?.parse().ok()?;
            if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
                return None;
            }
            return Some(Self::Git(year, month, day));
        }
        let mut parts = text.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        parts
            .next()
            .is_none()
            .then_some(Self::Release(major, minor, patch))
    }

    fn channel(self) -> &'static str {
        match self {
            Self::Git(..) => "git-version",
            Self::Release(..) => "release-version",
        }
    }
}

pub fn check(installed: &str, cancel: &CancellationToken) -> Option<String> {
    let current = SOURCE.installed(installed)?;
    let root = match SOURCE {
        Source::Windows => std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from),
        Source::Linux => std::env::var_os("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute()),
    }
    .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))?;
    let directory = match SOURCE {
        Source::Windows => root.join("BFFmpeg"),
        Source::Linux => root.join("BFFmpeg/upstream"),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    cached_update(&directory, current, now, || SOURCE.fetch(current, cancel))
}
fn cached_update(
    directory: &Path,
    current: Version,
    now: u64,
    fetch: impl FnOnce() -> Option<String>,
) -> Option<String> {
    fs::create_dir_all(directory).ok()?;
    let file = directory.join(current.channel());
    // Serialize simultaneous launches so only the first instance needs the network.
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))
        .ok()?;
    lock.lock().ok()?;
    let valid = |text: &str| Version::parse(text).is_some_and(|v| v.channel() == current.channel());
    let cache = fs::read_to_string(&file).unwrap_or_default();
    let mut lines = cache.lines();
    let checked = lines.next().and_then(|stamp| stamp.parse::<u64>().ok());
    let mut latest = lines
        .next()
        .filter(|text| valid(text))
        .unwrap_or_default()
        .to_owned();
    if !checked.is_some_and(|time| time <= now && now - time <= DAY) {
        // Remember failed attempts too, keeping the last known version when offline.
        if let Some(version) = fetch().filter(|text| valid(text)) {
            latest = version;
        }
        let temporary = file.with_extension("tmp");
        if fs::write(&temporary, format!("{now}\n{latest}\n")).is_ok() {
            let _ = fs::rename(temporary, file);
        }
    }
    (Version::parse(&latest)? > current).then_some(latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDirectory;

    #[test]
    fn linux_compares_distribution_versions_to_the_featured_release() {
        let linux = Source::Linux;
        for text in [
            "7:5.1.6-0+deb12u1",
            "5.1.6-1ubuntu1",
            "n5.1.6",
            "5.1.6+dfsg",
        ] {
            assert_eq!(linux.installed(text), Some(Version::Release(5, 1, 6)));
        }
        for text in [
            "N-123456-gabcdef",
            "2026-08-23-git-1019f8",
            "8.0-dev",
            "unknown",
        ] {
            assert_eq!(linux.installed(text), None);
        }
        let html = r#"<a href="https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz">Download</a>
            <a href="https://ffmpeg.org/releases/ffmpeg-8.0.1.tar.xz">Older</a>"#;
        assert_eq!(linux.latest(html).as_deref(), Some("9.1"));
        assert_eq!(linux.latest("unavailable"), None);
        assert_eq!(linux.latest(&html.replace("9.1", "invalid")), None);
        assert!(linux.link("9.1").1.ends_with("#build-linux"));
    }

    #[test]
    #[ignore = "requires curl and network access"]
    fn live_linux_release() {
        let latest = Source::Linux
            .fetch(Version::Release(5, 1, 6), &CancellationToken::default())
            .unwrap();
        println!("Latest upstream FFmpeg {latest}");
    }

    #[test]
    fn checks_only_after_a_day_and_compares_against_the_current_installation() {
        let directory = TestDirectory::new();
        let path = directory.path();
        let old = Version::Git(2026, 8, 23);
        let new = "2026-12-17-git-56e11dfd4e";
        assert_eq!(
            cached_update(path, old, 1, || Some(new.into())).as_deref(),
            Some(new)
        );
        assert_eq!(
            cached_update(path, old, DAY + 1, || panic!()).as_deref(),
            Some(new)
        );
        assert_eq!(
            cached_update(path, Version::parse(new).unwrap(), DAY + 1, || panic!()),
            None
        );
        assert_eq!(
            cached_update(path, old, DAY + 2, || None).as_deref(),
            Some(new)
        );
        assert_eq!(
            cached_update(path, old, DAY + 3, || panic!()).as_deref(),
            Some(new)
        );
        let release = Version::parse("8.0.9").unwrap();
        assert_eq!(
            cached_update(path, release, DAY + 3, || Some("8.0.10".into())).as_deref(),
            Some("8.0.10")
        );
    }
}
