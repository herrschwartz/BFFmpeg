use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn check(&self) -> io::Result<()> {
        if self.is_cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Encoding cancelled.",
            ))
        } else {
            Ok(())
        }
    }
}

/// Always reap an owned child, including early returns from monitoring errors.
pub struct ManagedChild(pub std::process::Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn command_without_window(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

pub fn ffmpeg_version(cancel: &CancellationToken) -> Option<String> {
    let output = output_with_timeout(
        command_without_window("ffmpeg").arg("-version"),
        Duration::from_secs(5),
        cancel,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    [output.stdout, output.stderr].iter().find_map(|bytes| {
        parse_ffmpeg_version(&String::from_utf8_lossy(bytes)).map(str::to_owned)
    })
}

fn parse_ffmpeg_version(banner: &str) -> Option<&str> {
    banner.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != "ffmpeg" || words.next()? != "version" {
            return None;
        }
        words.next().filter(|version| version.bytes().any(|b| b.is_ascii_digit()))
    })
}

pub fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> io::Result<Output> {
    cancel.check()?;
    let files = TemporaryOutputFiles::new();
    let stdout = File::create(&files.stdout)?;
    let stderr = File::create(&files.stderr)?;
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    let mut child = ManagedChild(command.spawn()?);
    let started_at = Instant::now();
    let status = loop {
        cancel.check()?;
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        if started_at.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "process produced no result within {} seconds",
                    timeout.as_secs()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    };

    Ok(Output {
        status,
        stdout: fs::read(&files.stdout)?,
        stderr: fs::read(&files.stderr)?,
    })
}

struct TemporaryOutputFiles {
    stdout: PathBuf,
    stderr: PathBuf,
}

impl TemporaryOutputFiles {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let prefix = format!("bffmpeg-command-{}-{nonce}", std::process::id());
        let directory = std::env::temp_dir();
        Self {
            stdout: directory.join(format!("{prefix}.stdout")),
            stderr: directory.join(format!("{prefix}.stderr")),
        }
    }
}

impl Drop for TemporaryOutputFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.stdout);
        let _ = fs::remove_file(&self.stderr);
    }
}

pub struct SleepInhibitor {
    #[cfg(target_os = "windows")]
    active: bool,
}

impl SleepInhibitor {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
            const ES_AWAYMODE_REQUIRED: u32 = 0x0000_0040;
            let previous = unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_AWAYMODE_REQUIRED)
            };
            Self {
                active: previous != 0,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if self.active {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDirectory;

    #[test]
    fn reads_release_and_git_versions_and_rejects_missing_versions() {
        assert_eq!(parse_ffmpeg_version("ffmpeg version 9.1 Copyright"), Some("9.1"));
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version 2026-08-23-git-1019f8f036-full_build-www.gyan.dev Copyright\r\n"),
            Some("2026-08-23-git-1019f8f036-full_build-www.gyan.dev")
        );
        assert_eq!(parse_ffmpeg_version("ffmpeg version\nlibavcodec 63"), None);
        assert_eq!(parse_ffmpeg_version("ffprobe version 9.1"), None);
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn detects_installed_ffmpeg_version() {
        let version = ffmpeg_version(&CancellationToken::default()).expect("FFmpeg version");
        println!("Detected FFmpeg {version}");
    }

    #[test]
    #[ignore = "child process fixture; launched by the cancellation test"]
    fn process_fixture() {
        if let Some(path) = std::env::var_os("BFFMPEG_PROCESS_FIXTURE") {
            std::fs::write(path, b"ready").unwrap();
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn cancels_and_reaps_a_running_probe_process() {
        let directory = TestDirectory::new();
        let marker = directory.path().join("ready");
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        let worker_marker = marker.clone();
        let worker = thread::spawn(move || {
            let mut command =
                command_without_window(std::env::current_exe().unwrap().to_str().unwrap());
            command
                .args(["--exact", "process::tests::process_fixture", "--ignored"])
                .env("BFFMPEG_PROCESS_FIXTURE", worker_marker);
            output_with_timeout(&mut command, Duration::from_secs(10), &worker_cancel)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let ready = marker.exists();
        let started = Instant::now();
        cancel.cancel();
        let error = worker.join().unwrap().unwrap_err();
        assert!(ready, "child must actually run before cancellation");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
