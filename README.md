A Batch encoder using FFmpeg

## Media inspection and track selection

The Files, Scale, Crop, Audio, Subtitles, and encoding workflows share the `media`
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

Changing the batch selection keeps audio settings and subtitle selections for
matching tracks. The Audio and Subtitles tabs identify saved choices that are
unavailable in the current batch and restore them if the tracks return.

Bitmap subtitles are retained as copies in MKV. They are omitted from MP4 and
WebM, whose text subtitles use `mov_text` and `webvtt`, respectively.

## Cropping video

Open the Crop tab after selecting video files. BFFmpeg samples nine evenly
spaced frames from the first selected video; use the slider to inspect them.
Drag a box on any sample to crop, or edit the new width, height, and position in
source pixels. The original dimensions remain visible above the image. Crop
values are rounded to even pixels for common video formats. **Clear crop**
restores the full frame. **Export this frame as JPEG** (or **Export cropped frame
as JPEG** when a crop is active) saves the selected frame cropped to the current
selection, or at its original resolution when no crop is selected.

The crop runs before scaling for previews and batch encodes. The same pixel
coordinates are applied to every selected video, so a video too small for the
crop reports an error when it is encoded.

Click **Enter Snip Mode** in the Crop tab to switch to a lightweight filmstrip
timeline for trimming the video. Drag the start or end handles (or use **Set
Start** / **Set End**), click or scrub along the filmstrip, step frame-by-frame
or by second (`Space` plays/pauses silent FFmpeg preview, `Left`/`Right` steps
frames), and drag or adjust crop coordinates on the live preview. While a Snip
Mode trim is active, Preview and Batch encodes apply that trim range (overriding
manual Clip settings in the Video tab) and warn before applying the trim across
multiple selected batch files. Click **Exit Snip Mode** to return to the
nine-frame crop view while keeping your trim.

Snip Mode and Crop use the first video track that contains moving footage.
When transcoding video, BFFmpeg excludes embedded cover pictures from the
video encoder so a still image cannot hold up clip output and progress reports.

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

MKV and MP4 default to copying every source audio track, including with AV1
presets. Turn off **Copy all audio tracks (passthrough)** to configure individual
tracks. While passthrough is enabled it overrides preset and advanced audio
encoder settings.

Selecting WebM automatically switches the Audio tab to Opus at 192 kbps and
disables audio passthrough. Opus is the only audio codec offered for WebM;
existing Opus bitrate selections are retained. Switching back to MKV or MP4 restores
the previous passthrough or custom codec setting. Presets and advanced parameters cannot override WebM's
Opus audio setting.

The Opus bitrate menu includes speech rates starting at 6 kbps and higher music
and surround rates. Choices follow the output channel count: up to 256 kbps
for mono, 512 kbps for stereo, 1536 kbps for 5.1, and 2048 kbps for eight-channel
sources. Downmixing automatically reduces a bitrate above the new limit.

Bundled AV1 presets now include Fast, Balanced, Film, and HDR choices for software
SVT-AV1, plus Fast, Balanced, and High Quality choices for NVIDIA NVENC. These
presets use 10-bit video and default to audio passthrough. The SVT-AV1 Film preset uses CRF 20
and explicitly enables film-grain synthesis, while the SVT-AV1 HDR preset targets HDR10
(BT.2020 / PQ) with HDR psychovisual tuning.
NVENC presets require a GPU and driver that support AV1 encoding. Select an
SVT preset for software encoding. The other AV1 presets do not force HDR color tags;
choose the output container separately in the Files tab.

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
