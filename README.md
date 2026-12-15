<div align="center">

<img src="desktop/icons/hicolor/256x256/apps/sonori.png" alt="Sonori icon" width="128" height="128">

# Sonori

**Local AI dictation for Linux: speak, and the text lands where you type**

Real-time or on-demand transcription, entirely on your device.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform: Linux](https://img.shields.io/badge/Platform-Linux%20x86__64-orange.svg)](#system-requirements)
[![Wayland](https://img.shields.io/badge/Wayland-Layer%20Shell-blueviolet.svg)](#compositor-wayland)

<br>

![Sonori: the tile at the pointer shows the words while you speak, then types them into the editor](assets/sonori-demo.gif)

**[▶ Watch the full demo (39 s)](assets/sonori-demo.mp4)**: dictation with live words, the quick menu, and Settings

</div>

---

> **Note:** Active development. You may encounter bugs or instability as new features are added.

## Features

### Core
- **Local AI Processing** - All transcription happens on your device, no cloud services required
- **Multi-Backend Support** - Choose between Granite 5.0, Parakeet TDT, Moonshine v2, Nemotron 3.5 ASR, and Whisper.cpp (plus opt-in CTranslate2)
- **Shared STT Runtime** - Speech capture, VAD, model downloads, and backend inference are provided by the reusable [`speechcore`](https://crates.io/crates/speechcore) crate ([source](https://github.com/0xPD33/speechcore)), maintained as a separate dependency and pulled in automatically when building
- **Dual Transcription Modes** - Real-time continuous transcription or manual on-demand sessions
- **Voice Activity Detection** - Uses Silero VAD for accurate speech detection
- **First-run setup** - Compare model speeds on a bundled recording and choose which model to download.

### Interface
- **Cursor Mode** (default) - A small glass tile follows your pointer while you dictate, and a bubble shows the text. A bubble for a failed paste stays until you close it, and you can drag it aside
- **Quick Menu** - Hold the hotkey (or run `sonori menu`) for language, Magic Mode, output, model, display, and your last five dictations
- **Model Picker** - Choose from six presets including Granite 5.0, Parakeet v2 and v3, Moonshine v2, Nemotron 3.5 and Whisper turbo.
- **Settings Window** - `sonori settings` or the tray opens every option; `sonori settings speech` opens one section. Shows the installed version and checks GitHub Releases for updates
- **Transparent Overlay** - A fixed panel at the bottom of the screen with a spectrogram and typewriter text; used in real-time mode and on X11, or set `display_mode = "Overlay"`
- **CLI Mode** - Run without GUI using `--cli` flag for headless/terminal usage
- **System Tray Integration** - Quick access with window control and status display
- **`sonori doctor`** - Checks what your desktop supports and prints a report

<table>
  <tr>
    <td align="center" valign="top"><img src="assets/sonori-menu.gif" alt="The quick menu at the pointer: language, Magic Mode, output, model, display, and recent dictations" width="420"><br><sub>The quick menu opens at the pointer</sub></td>
    <td align="center" valign="top"><img src="assets/sonori-settings.gif" alt="The Settings window steps through General, Speech, Look, Words, and Advanced" width="420"><br><sub>Settings: every option, saved at once</sub></td>
  </tr>
</table>

### Optional Features
- **GPU Acceleration** - Vulkan rendering, Whisper.cpp Vulkan, Magic Mode (`llama.cpp`) Vulkan, and optional ONNX Runtime CUDA/TensorRT (`ort-cuda`, `ort-tensorrt`) for Granite, Parakeet, Moonshine, and Nemotron
- **Global Shortcuts** - System-wide hotkeys via XDG Desktop Portal (e.g., Super+\ to toggle recording)
- **Auto-Paste** - Pastes into the focused app with the right shortcut (Ctrl+Shift+V in terminals, Ctrl+V elsewhere), notices when no app took the paste, and restores your clipboard afterwards
- **Type Mode** - Inserts the text through the input method protocol on niri and Sway: no clipboard and no key events
- **Sound Feedback** - Audio cues for recording state changes
- **Magic Mode** - Post-process transcriptions through a local LLM to clean up grammar, remove filler words, and improve readability
- **Words While You Speak** (off by default) - The bubble shows your words while you dictate. It needs a GPU and a fast model such as Parakeet; see [CONFIGURATION.md](CONFIGURATION.md#live-words-ui_configlive_text)
- **Training Data** (off by default) - Saves the audio and text of each dictation in the NeMo manifest format, so you can test or fine-tune a model on your own voice; see [CONFIGURATION.md](CONFIGURATION.md#training-data-training_data)

Sonori keeps no dictation on disk unless you turn on the history or the training data. Settings shows a warning before either turns on.

### Roadmap

**Planned:**
- Better error handling and UI improvements
- CUDA support for GPU acceleration
- Additional local AI backends
- Optional cloud API support (Deepgram, OpenAI)

**Not Planned:**
- GUI framework (custom wgpu/wgsl implementation by design)
- Windows/macOS support (contributions welcome)

## System Requirements

**Platform:** Linux x86_64 only

**Tested on:** NixOS with niri and KDE Plasma/KWin. VM tests run Sway, Hyprland, KDE Plasma, and GNOME (`nix build .#checks.x86_64-linux.vm-sway -L`)

### Compositor (Wayland)

| Protocol | Required | Purpose |
|----------|----------|---------|
| `zwlr_layer_shell_v1` | **Yes** | Cursor mode and the overlay |
| `zwlr_data_control_v1` | No | Paste check and clipboard restore |
| `zwp_input_method_manager_v2` | No | Type mode without key events (fallback: wtype/dotool) |
| XDG Portal: GlobalShortcuts | No | System-wide hotkeys |
| XDG Portal: RemoteDesktop | No | Auto-paste via portal (fallback: wtype/dotool) |

**Compositor Compatibility:**
| Compositor | Status |
|------------|--------|
| niri | ✅ Full support (bind `sonori toggle` to a key) |
| KDE Plasma (KWin) | ✅ Full support |
| Sway | ✅ Full support (bind `sonori toggle` to a key) |
| Hyprland | ✅ Works in the VM test |
| GNOME (Mutter) | ❌ No layer shell (use CLI mode) |

### Hardware
- **GPU:** Vulkan-capable with appropriate drivers
- **Audio:** Working microphone, PipeWire or PulseAudio

## Installation

Prebuilt files are on the [Releases page](https://github.com/0xPD33/sonori/releases/latest). Before each release, CI smoke-tests the AppImage, tarball, `.deb`, and `.rpm` packages on Ubuntu 24.04, Debian, Fedora, and Arch.

Portable bundles include ONNX Runtime, PortAudio, OpenSSL 3, and JACK. Your system supplies:
- a Vulkan driver for your GPU and the Vulkan loader (`libvulkan1`, `vulkan-loader`, or `vulkan-icd-loader`)
- ALSA (`libasound2t64`, `alsa-lib`), which every desktop install includes
- `wl-clipboard`, and `wtype` or `dotool`, for copy and auto-paste

### AppImage (Universal Linux)

```bash
chmod +x Sonori-*-x86_64.AppImage
./Sonori-*-x86_64.AppImage
```

The AppImage uses a static FUSE3 runtime and ships `.zsync` files for delta updates. If FUSE is unavailable, start it with `--appimage-extract-and-run`.

### Debian / Ubuntu (`.deb`)

```bash
sudo apt install ./sonori_*_amd64.deb
```

### Fedora / RHEL (`.rpm`)

```bash
sudo dnf install ./sonori-*-1.x86_64.rpm
```

### Release Tarball

```bash
tar -xzf sonori-*-x86_64-linux.tar.gz
./sonori-*-x86_64-linux/sonori
```

The tarball also holds the desktop file and the icons in `share/`.

### NixOS

```bash
# Try without installing
nix run github:0xPD33/sonori

# Install to profile
nix profile add github:0xPD33/sonori

# Fast ONNX-only build (Granite, Parakeet, Moonshine, Nemotron; no whisper.cpp or Magic Mode)
nix run github:0xPD33/sonori#sonori-onnx
```

Or add to your flake:
```nix
{
  inputs.sonori.url = "github:0xPD33/sonori";
  # Full build: inputs.sonori.packages.${system}.default
  # ONNX-only build: inputs.sonori.packages.${system}.sonori-onnx
}
```

### Building from Source

Sonori depends on [**speechcore**](https://github.com/0xPD33/speechcore) (the shared speech-to-text runtime). Cargo fetches it as a git dependency, so you need no manual checkout. The system dependencies below cover both crates.

**Prerequisites:** [rustup](https://rustup.rs/). It installs the Rust version that `rust-toolchain.toml` pins.

**Debian/Ubuntu, Fedora, Arch, and their derivatives (Omarchy, Manjaro, Pop!_OS, ...):**

```bash
git clone https://github.com/0xPD33/sonori
cd sonori
scripts/install-deps.sh             # distro packages + ONNX Runtime 1.22.0 in /usr/local (uses sudo)
export $(scripts/install-deps.sh --env)
cargo build --release
./target/release/sonori
```

For a faster ONNX-only build without Whisper.cpp or Magic Mode (`llama.cpp`):
```bash
cargo build --release --no-default-features --features "backend-granite,backend-parakeet,backend-moonshine,backend-nemotron"
```

**Cargo feature flags:**
- **Default:** `backend-granite`, `backend-parakeet`, `backend-moonshine`, `backend-nemotron`, `backend-whisper-cpp`, `magic-mode`
- **Opt-in:** `backend-ctranslate2` (requires CTranslate2 and SentencePiece), `ort-cuda`, `ort-tensorrt`

CI builds with this script on Ubuntu 24.04, Debian stable, Fedora, and Arch, and repeats the build every week. On other distros, install the equivalents of the packages that the script lists.

<details>
<summary><strong>NixOS</strong></summary>

```bash
nix develop  # All dependencies included
cargo build --release
```
</details>

### Desktop Integration

**NixOS:** Automatic via Nix flake.

**Other distributions:** run this from a source checkout. It installs the desktop file, the AppStream metadata, and the icons. The desktop file starts `sonori`, so put the binary on your `PATH`.
```bash
./install-desktop.sh --user        # User installation (recommended)
sudo ./install-desktop.sh --system # System-wide installation
```

See [desktop/README.md](desktop/README.md) for details.

## Usage

### GUI Mode (Default)

```bash
sonori
```

On the first launch, choose **English** or **Auto detect** and select a model.
**Test speed** downloads the selected model if needed and times a short English recording without using the microphone.
After two tests, Sonori marks the fastest model. The test measures speed only.
**Start Sonori** saves your selection. **Quit** leaves setup for the next launch.

1. In cursor mode, a short notice says that Sonori is ready and which hotkey is bound
2. **Manual mode** (default): Press the global hotkey (default `Super+\`) or run `sonori toggle` to start and stop a session. A glass tile follows your pointer while you talk; the text is pasted into the focused app. Long dictations are transcribed at pauses while you speak, so the text arrives soon after you stop
3. **Quick menu:** Hold the hotkey, or run `sonori menu`
4. **Real-time mode:** Recording starts automatically, and the transparent overlay shows the text
5. With the overlay, use its buttons to copy text, clear history, switch modes, or exit
6. On X11, `Tab` also toggles a manual session while the overlay has keyboard focus. On Wayland the overlay never takes focus, so the paste lands in your app.

### CLI Mode

```bash
sonori --cli
```

- Transcription appears directly in terminal
- Real-time mode: auto-starts recording
- Manual mode: use spacebar to start/stop
- `Ctrl+C` to exit

### Command Line Options

| Option | Description |
|--------|-------------|
| `--cli` | Run in CLI mode without GUI |
| `--mode <realtime\|manual>` | Set transcription mode (default: manual) |
| `--manual` | Shorthand for `--mode manual` |
| `--help` | Show help information |
| `--version` | Display version |

### IPC Commands (External Control)

Control a running Sonori instance via CLI subcommands. Useful for compositor keybindings on niri, sway, etc. where XDG GlobalShortcuts portal isn't available.

```bash
sonori toggle      # Toggle recording on/off
sonori start       # Start recording session
sonori stop        # Stop recording session
sonori cancel      # Cancel session without processing
sonori status      # Get current status (JSON): mode, backend, hotkey
sonori switch-mode manual|realtime
sonori copy-last   # Copy the last transcript to the clipboard
sonori copy-original # Copy the last transcript before Magic Mode
sonori paste-last  # Paste the last transcript again
sonori magic       # Turn Magic Mode on or off
sonori language de # Set the transcription language (applies from the next recording)
sonori menu        # Open or close the quick menu
sonori settings    # Open the Settings window (add a section: general, speech, microphone, look, words, advanced)
sonori doctor      # Check what this desktop supports
```

Starting `sonori` while another instance runs replaces that instance.

**Example niri keybinding** (`~/.config/niri/config.kdl`):
```kdl
binds {
    Mod+backslash { spawn "sonori" "toggle"; }
}
```

## Configuration

You do not need to edit a file to configure Sonori. Four methods keep your settings in sync:

1. **First-run setup** - On the first GUI launch, choose English or Auto detect, pick a model, and run an optional local speed test. Sonori picks CPU or GPU defaults for your hardware.
2. **Settings window** - Open with `sonori settings`, the tray icon, or **More settings…** in the quick menu. Covers General, Speech, Microphone, Look, Words (vocabulary and replacements), and Advanced. Every change saves immediately and applies live when possible.
3. **Quick menu** - Hold the hotkey or run `sonori menu` to switch Language, Magic Mode, Output mode, Model, Display mode, or paste one of your last five dictations.
4. **Config file (`~/.config/sonori/config.toml`)** - Full TOML reference for dotfiles, scripting, and file-only options (microphone device, custom Magic Mode model or prompt, custom history/training paths, and fine VAD timings). Set `SONORI_CONFIG_PATH` to use another path.

Existing configurations and CLI launches skip first-run setup. Without a config file, CLI mode defaults to Whisper.cpp (or Granite 5.0 in `sonori-onnx`).

See the [Configuration Guide](./CONFIGURATION.md) for every Settings section, model option, and `config.toml` key:
- **Granite 5.0** - Fast CPU-friendly ONNX model, 7 languages
- **Parakeet TDT** - NVIDIA NeMo ONNX model: v2 (English-only, highest English accuracy) and v3 (25 European languages)
- **Moonshine v2** - Low-latency streaming ONNX backend (English, plus German/Spanish/Japanese variants)
- **Nemotron 3.5 ASR** - Streaming ONNX model (15 languages, including Japanese, Korean, Hindi, and Arabic)
- **Whisper.cpp** - GGML models (99 languages, optional Vulkan GPU acceleration)

## Troubleshooting

Run `sonori doctor` first. It checks the compositor, portals, paste helpers, GPU, and microphones, and prints what works. It changes nothing. Paste its output into a bug report.

### Wayland / Layer Shell

Sonori uses `zwlr_layer_shell_v1` for the transparent overlay.

- Verify Wayland session: `echo $XDG_SESSION_TYPE` should return `wayland`
- Check [Compositor Compatibility](#compositor-wayland) table above
- GNOME/Mutter doesn't support layer shell - use CLI mode (`--cli`)

### Vulkan / GPU

Required for UI rendering and optional GPU-accelerated transcription.

- Install the Vulkan loader and the driver for your GPU: `mesa-vulkan-drivers` on Debian/Ubuntu and Fedora; `vulkan-radeon`, `vulkan-intel`, or `nvidia-utils` on Arch
- Test with: `vulkaninfo` or `vkcube`
- For GPU transcription: enable `gpu_enabled = true` in `[backend_config]`

### XDG Desktop Portal Features

**Global Shortcuts** (`enable_global_shortcuts` in `[portal_config]`):
- Requires KDE Plasma 6+ or GNOME 45+
- Accept permission dialog on first run
- Check portal is running: `systemctl --user status xdg-desktop-portal`

**Auto-Paste** (`enable_xdg_portal` in `[portal_config]`):
- Uses XDG RemoteDesktop portal for keyboard injection (KDE Plasma)
- Falls back to `wtype` when portal is unavailable (sway, Hyprland, niri, river, labwc, COSMIC)
- Falls back to `dotool` if wtype also fails (works on all compositors via uinput — requires `input` group membership)
- Puts the text in the clipboard, then sends the paste shortcut. `paste_shortcut = "auto"` (the default) asks niri, Sway, or Hyprland which app has focus: terminals get Ctrl+Shift+V, other apps Ctrl+V. `ctrl_shift_v` or `ctrl_v` forces one shortcut
- With `zwlr_data_control_v1` (every compositor but GNOME), Sonori sees whether an app read the paste. If none did, the bubble says "Not pasted — it is in the clipboard". After a good paste, Sonori restores your old clipboard
- A portal paste that fails falls back to wtype/dotool; if every method fails, the bubble says "Copied, paste failed" and the text stays on the clipboard
- `output_mode` (Settings → General → Output) picks `Paste`, `Type` (inserts the text through the input method protocol on niri and Sway, else wtype/dotool types it; the clipboard stays untouched) or `Clipboard` (copy only)

### Model Issues

**Long dictations:** Sonori cuts a long manual recording at the first pause after `chunk_duration_seconds` (in `[manual_mode_config]`) and transcribes each part while you speak. Whisper's 448-token limit can still truncate very dense speech in one part; a lower `chunk_duration_seconds` (15-25) helps.

**Granite 5.0:** Auto-downloads its ONNX files into `~/.cache/speechcore/models/`. Runs fast on CPU and supports 7 languages.

**Parakeet TDT:** Uses INT8 split ONNX models (auto-downloaded from Hugging Face into `~/.cache/speechcore/models/`). Choose `parakeet-tdt-0.6b-v2` for English or `parakeet-tdt-0.6b-v3` for 25 European languages.

**Moonshine:** Auto-downloads ONNX models. Streaming v2 models (`streaming-small`, `streaming-medium`, `streaming-tiny`) live-update while you speak. For legacy merged models (`tiny`, `base`), if you see decoder input errors, set `[moonshine_options].enable_cache = false` and retry.

**Nemotron 3.5 ASR:** Uses split INT4 ONNX models auto-downloaded from Hugging Face. Reads `general_config.language` (for example `de`, `de-DE`, or `auto`).

**Opt-in CTranslate2 conversion (`--features backend-ctranslate2`):** If automatic conversion fails:
```bash
# NixOS
nix-shell model-conversion/shell.nix
ct2-transformers-converter --model your-model --output_dir ~/.cache/speechcore/models/your-model-ct2 --copy_files preprocessor_config.json tokenizer.json

# Other distros
pip install -U ctranslate2 huggingface_hub torch transformers
ct2-transformers-converter --model your-model --output_dir ~/.cache/speechcore/models/your-model-ct2 --copy_files preprocessor_config.json tokenizer.json
```

## Known Issues

- GNOME has no layer shell; Sonori runs there only in CLI mode
- Chromium and Electron apps take Type mode text only with `--enable-wayland-ime`; otherwise Sonori types keys
- Transcription accuracy depends on backend and model quality
- CPU usage can be high when idle (buffer size related)

## Contributing

Contributions welcome! Whether fixing bugs, adding features, improving docs, or testing on different distributions.

**Getting Started:**
- See [ARCHITECTURE.md](./ARCHITECTURE.md) to understand the codebase
- Check planned features and known issues above
- Test on your distribution
- Open an issue or PR

## Credits

- [Rust](https://www.rust-lang.org/)
- [CTranslate2](https://github.com/OpenNMT/CTranslate2) / [Faster Whisper](https://github.com/SYSTRAN/faster-whisper)
- [whisper.cpp](https://github.com/ggerganov/whisper.cpp) / [whisper-rs](https://codeberg.org/tazz4843/whisper-rs)
- [ONNX Runtime](https://github.com/microsoft/onnxruntime)
- [OpenAI Whisper](https://github.com/openai/whisper)
- [Moonshine](https://github.com/moonshine-ai/moonshine)
- [NVIDIA NeMo / Parakeet TDT](https://github.com/NVIDIA/NeMo)
- [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx)
- [Silero VAD](https://github.com/snakers4/silero-vad)
- [CPAL](https://github.com/RustAudio/cpal)
- [Winit Fork](https://github.com/SergioRibera/winit)
- [WGPU](https://github.com/gfx-rs/wgpu)

## License

MIT License - see [LICENSE](LICENSE) for details.
