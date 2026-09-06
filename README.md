A Batch encoder using FFmpeg

## Media inspection and track selection

The Files, Scale, Audio, Subtitles, and encoding workflows share the `media`
module. Inspection results are reused across tabs and encoding jobs; a change
to a source file's size or modification time invalidates its cached result.
Background inspection continues to update application state when you switch tabs.
Folder reads also run in the background, and the file list renders only visible
rows. Opening another folder cancels the old scan and discards its pending results.
Packet sampling for missing audio bitrates is requested separately by file details
and target-size encoding, so basic tab scans do not wait for it.

Batch audio selections follow matching codec, language, and channel count.
Subtitle selections follow matching codec, language, and title. Each input's
stream indexes are resolved separately, so track order can differ between files.
Encoding requires completed, successful inspections when custom track selection
is enabled. Missing matching tracks produce an error instead of silently selecting
an unrelated stream. Tracks with identical identifying metadata are matched in
their source order.

Bitmap subtitles are retained as copies in MKV. They are omitted from MP4 and
WebM, whose text subtitles use `mov_text` and `webvtt`, respectively.

## Cancelling an encode

Use **Cancel encoding** in the progress overlay to stop a preview or batch.
Cancellation terminates the current FFmpeg or FFprobe process and skips the
remaining batch jobs. Completed outputs are kept. An unfinished output from the
cancelled job may remain and should be removed before retrying if it is unwanted.
Closing the application also cancels the active encoding worker and waits for
its child process to exit.

## Code organization

- `media.rs`: shared metadata inspection and caching.
- `scan.rs`: cancellable workers, bounded progress updates, and completion handling.
- `library.rs`: supported extensions and directory enumeration.
- `arguments.rs`: FFmpeg option lookup and editing; managed options use the last
  value and replace duplicates while preserving ordered stream mappings.
- `media_values.rs`: shared time, frame-rate, bitrate, and file-size helpers.
- `controllers/` and `views/`: feature decisions and rendering. Scan results are
  borrowed separately from editable settings instead of cloned for each frame.

## Building BFFmpeg

### Requirements

- A recent stable version of [Rust](https://www.rust-lang.org/tools/install)
- FFmpeg and FFprobe available on your system `PATH`
- Git

Verify the required tools:

```text
rustc --version
cargo --version
ffmpeg -version
ffprobe -version
```

Some included presets use NVIDIA NVENC. These require a supported NVIDIA GPU, current drivers, and an FFmpeg build with NVENC enabled. CPU-based x264 and x265 presets do not require NVIDIA hardware.

### Clone the repository

```bash
git clone <repository-url>
cd encodef
```

Replace `<repository-url>` with the URL of the BFFmpeg repository.

### Windows

Install Rust using `rustup`, then install an FFmpeg build and add its `bin` directory to your system `PATH`.

Build a release executable:

```powershell
cargo build --release
```

The executable will be created at:

```text
target\release\bffmpeg.exe
```

Copy the configuration file beside the executable:

```powershell
Copy-Item config.json target\release\config.json
```

Run BFFmpeg:

```powershell
.\target\release\bffmpeg.exe
```

For a portable distribution, place these files together in the same folder:

```text
BFFmpeg/
├── bffmpeg.exe
└── config.json
```

### Linux

Install the compiler, common desktop dependencies, and FFmpeg. On Debian or Ubuntu:

```bash
sudo apt update
sudo apt install build-essential pkg-config libx11-dev libxkbcommon-dev libwayland-dev libssl-dev ffmpeg
```

Install Rust if it is not already installed:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

Build BFFmpeg:

```bash
cargo build --release
```

Copy the configuration beside the executable:

```bash
cp config.json target/release/config.json
```

Run it:

```bash
./target/release/bffmpeg
```

The packaged directory should contain:

```text
BFFmpeg/
├── bffmpeg
└── config.json
```

### Development build

To compile and run BFFmpeg directly from the repository:

```bash
cargo run
```

During development, BFFmpeg will find `config.json` in the repository working directory. Packaged builds should keep `config.json` beside the executable.

### Tests

Run the automated test suite with:

```bash
cargo test
```

With FFmpeg installed, run the encoding integration tests explicitly:

```bash
cargo test controllers::encoding -- --ignored
```

These generate temporary media to verify track mapping, cancellation, progress,
and target-size encoding. The target-size test also requires SVT-AV1 support.

Check the project without producing a complete executable:

```bash
cargo check
```

### Configuration and permissions

BFFmpeg saves user-created presets back to `config.json`. The application directory must therefore be writable.

Avoid installing BFFmpeg and its configuration directly under protected locations such as `C:\Program Files` unless configuration storage is changed to a user-writable directory.

### Troubleshooting

If BFFmpeg cannot find FFmpeg, confirm these commands work from the same terminal used to launch the application:

```bash
ffmpeg -version
ffprobe -version
```

On Windows, check whether the installed FFmpeg build supports NVIDIA encoding:

```powershell
ffmpeg -encoders | Select-String nvenc
```

On Linux:

```bash
ffmpeg -encoders | grep nvenc
```

If NVENC is unavailable, select one of the software x264 or x265 presets instead.
