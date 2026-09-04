use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn output_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let files = TemporaryOutputFiles::new();
    let stdout = File::create(&files.stdout)?;
    let stderr = File::create(&files.stderr)?;
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    let mut child = command.spawn()?;
    let started_at = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started_at.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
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
