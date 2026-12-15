# TALIA Desktop

A compact desktop recorder for local microphones and the TALIA Band. Recordings stay on your computer until you upload them to the self-hosted transcription service; there is no hosted account or telemetry service.

Built at Exowatt for anyone who needs a local meeting recorder and a replaceable transcription backend.

## Quick start

1. Start the self-hosted transcription service from the repository root:

   ```sh
   cd services/transcribe
   uv sync
   export TALIA_API_TOKEN="$(openssl rand -hex 32)"
   uv run talia-transcribe
   ```

   The service listens at `http://127.0.0.1:8787` by default. Keep the token for the next step.

2. In another terminal, build and run the desktop app:

   ```sh
   cd apps/desktop
   pnpm install
   pnpm tauri dev
   ```

3. Open **Settings**, set the transcription URL to `http://127.0.0.1:8787`, enter the `TALIA_API_TOKEN`, and save. Press **F9** to start or stop a recording. The service's mock backend is the default and needs no model downloads.

The desktop app stores the token in the operating system credential store where available. Recordings and transcripts remain on disk; configure a different recordings folder in Settings if desired.

## Desktop development

```sh
cd apps/desktop
pnpm install --frozen-lockfile
pnpm build
cd src-tauri
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
```

On Linux, install the Tauri/WebKit development packages before compiling:

```sh
sudo apt-get update
sudo apt-get install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libasound2-dev libxdo-dev libdbus-1-dev
```

Bluetooth LE support is optional and disabled by default. Build it with `cargo build --locked --features ble` (or run the tests and Clippy with that feature); Linux builds with BLE also need `libdbus-1-dev`.

Useful test hooks include `TALIA_FAKE_INPUT=sine` for a generated audio source, `TALIA_RECORDINGS_DIR` and `TALIA_CONFIG_DIR` for isolated test data, and `TALIA_SEGMENT_SECONDS` to shorten recording segments. `TALIA_BAND_ADDR` selects the loopback address used by the Band emulator, and `TALIA_OPEN_WINDOW=1` opens the window at startup.

## Transcription service

The service has a dependency-light mock backend for development, a CPU Whisper backend, and an optional NeMo pipeline for GPU inference. See [`services/transcribe/README.md`](services/transcribe/README.md) for configuration, API details, model licenses and deployment notes.

## Platform notes

- **macOS:** the first recording prompts for microphone permission. Function keys may control brightness or media; hold **fn** or choose another shortcut such as F13 or `Alt+Shift+R`.
- **Windows:** recording uses the default WASAPI input device.
- **Linux:** global shortcuts work under X11. Wayland compositors generally block global key grabs. The BLE feature needs a build with the optional Bluetooth dependency.

TALIA Band communicates using the public [`talia-band` protocol](https://github.com/couplet-physical-ai/talia-band/blob/main/docs/protocol.md). The app supports its loopback TCP emulator by default and Bluetooth LE when compiled with the `ble` feature.

## Security

The transcription token is saved in the system credential store where supported. If no credential store is available, TALIA writes it in the per-user settings file with restrictive permissions. Recordings and transcript files are private to the user by default. Do not expose the service over an untrusted network without HTTPS and an appropriate access boundary.
