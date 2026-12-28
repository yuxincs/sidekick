<p align="center">
  <img src="custom_components/sidekick/brand/icon@2x.png" alt="Sidekick logo" width="96" height="96">
</p>

# Sidekick

[![Tests](https://github.com/yuxincs/sidekick/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/yuxincs/sidekick/actions/workflows/test.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust: 2024 edition](https://img.shields.io/badge/Rust-2024_edition-orange?logo=rust)](Cargo.toml)
[![Platforms: macOS, Windows, Linux](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-2082dc)](#desktop-apps-and-startup)
[![Home Assistant: 2026.2.3+](https://img.shields.io/badge/Home_Assistant-2026.2.3%2B-18bcf2?logo=homeassistant&logoColor=white)](#pair-a-computer)
[![HACS: Custom integration](https://img.shields.io/badge/HACS-Custom_integration-41bdf5)](#pair-a-computer)

A standalone desktop companion for Home Assistant on Windows, macOS, and Linux. Sidekick opens an **outbound encrypted WebSocket** to Home Assistant, pushes CPU and RAM usage and available CPU and GPU temperatures, and receives permitted shutdown and speaker mute/unmute requests. Desktop machines need no LAN listener or inbound firewall exception.

Sidekick uses a one-time pairing code and administrator approval in Home Assistant. It never needs your Home Assistant password, user access token, or refresh token. All sensors and remote controls start disabled and are controlled locally.

## Pair a computer

1. In Marketplace/HACS, add `https://github.com/yuxincs/sidekick` as a custom repository of type **Integration**, then install Sidekick and restart Home Assistant. Alternatively, extract the integration archive into your Home Assistant configuration directory so `custom_components/sidekick` exists, then restart. Install the desktop app separately on each computer.
2. Make sure your Home Assistant HTTPS address works with a trusted certificate, either on HASS itself or through a TLS reverse proxy. With a proxy, configure Home Assistant's trusted proxies and forwarded headers correctly. Both pairing and device endpoints reject plain HTTP.
3. In **Settings → Devices & services → Add integration → Sidekick**, a four-group pairing code appears. It expires after five minutes.
4. For a terminal or server, follow [command-line setup](#command-line-and-headless-setup). For desktop setup, launch Sidekick. Its first launch opens a native Connection settings window; you can also open it from the S tray/menu-bar icon. Enter your HASS HTTPS address and the pairing code.
5. Sidekick displays a six-digit confirmation number. Return to the HASS flow, select Submit, verify the computer and matching number, check the confirmation box, and approve.
6. The credential is saved, and Sidekick connects automatically. Choose what to share or allow in **Connection settings → Sharing & controls** or the tray.

The integration creates CPU and RAM usage sensors, CPU and GPU temperature sensors, a shutdown button, a Mute switch (on means muted), and a diagnostic Connection binary sensor. Metrics and actions disabled locally are unavailable. Connection remains visible even when no metrics are exposed. When the computer sleeps or powers off, Connection turns off, the other entities become unavailable, and cached metrics are cleared without error logs or setup retries. A new connection becomes available only after a fresh valid snapshot. Previously recorded history is retained when sharing is disabled.

Settings and the CLI display CPU usage as a percentage with two decimal places. The Home Assistant integration suggests the same precision and preserves the full reading for automations.

Sidekick sends the amount of RAM in use as whole bytes (`memory_bytes` in `sidekick status --json`). Settings and the CLI display decimal GB (1 GB = 1,000,000,000 bytes). Home Assistant suggests GB and lets you choose another unit in the sensor settings.

Update both Sidekick and the Home Assistant integration for byte readings. No new pairing is needed. If you already have a percentage-based RAM sensor, use **RAM used** for the new readings and adjust any dashboard cards or automation thresholds. The old sensor keeps its separate history. With an older agent, the new RAM sensor stays unavailable.

Home Assistant may be on a hostname or IP, but the certificate must match that address. Private CAs can be trusted through your OS certificate store. There is no option to disable certificate verification or pair over plaintext LAN connections. One Sidekick installation connects to one Home Assistant instance at a time.

The integration bundles Sidekick’s S icon in standard and high-resolution sizes. Home Assistant 2026.3 or later displays this local branding; earlier supported versions continue to work without it. After updating the integration, restart Home Assistant to load the branding.

## Command line and headless setup

You can pair and configure Sidekick without a desktop session. Run the commands as the account that will run Sidekick. Use the same executable and profile for each step.

| Platform | Executable to use for `sidekick` below |
| --- | --- |
| macOS | `/Applications/Sidekick.app/Contents/MacOS/sidekick` |
| Windows | The downloaded `.exe` in PowerShell, for example `.\sidekick.exe` if renamed |
| Linux | `/usr/bin/sidekick` for the Debian package, `~/.local/share/host-agent/sidekick` for a default per-user install, or `./sidekick` in the extracted folder |

Start the [Home Assistant pairing flow](#pair-a-computer) to get a code, then run the following command with your Home Assistant address.

```sh
sidekick pair https://ha.example.com:8123
```

Enter the code at the hidden prompt. Compare the six digits printed in the terminal with Home Assistant and approve only if they match. For scripts, pipe a single line from a secret source into `sidekick pair https://ha.example.com:8123 --code-stdin`. The code stays out of the argument list. Approval in Home Assistant is still required. Running `pair` again supports Home Assistant’s **Reconfigure** flow.

```sh
sidekick config set --cpu on --memory on --interval 5
sidekick config set --cpu-temperature on --gpu-temperature on
sidekick config set --audio off --shutdown off
sidekick start
sidekick status --json
```

Each `config set` saves the supplied options together and leaves all others unchanged. Use `on` or `off` for permissions and 1–3600 seconds for `--interval`. Audio includes mute state and control. Shutdown grants permission for future Home Assistant requests. All permissions default to off.

In a terminal or SSH session, running `sidekick` starts a background daemon and returns when the local control channel is ready. You can close the terminal. Pairing and connecting to Home Assistant are separate from starting the process. Opening the desktop app still launches the tray.

| Command | Effect |
| --- | --- |
| `sidekick start` or `sidekick --headless` | Start the daemon or show the running headless agent’s status. |
| `sidekick status` or `sidekick config show` | Show the process ID, pairing, credential store, connection, settings and live readings. |
| `sidekick restart` | Stop the headless agent, wait for it to release the profile, then start a daemon using this executable. If stopped, just start it. |
| `sidekick stop` | Stop the headless agent for this profile. Keep the pairing, settings and startup preference. |
| `sidekick --foreground` | Run without a tray and stay attached for a service manager or debugging. Ctrl+C stops it. |
| `sidekick --tray` | Open the desktop app from a terminal. Stop the daemon first if it owns this profile. |
| `sidekick startup` | Show this profile’s startup mode. The JSON field `startup` is `off`, `tray`, `headless` or `boot` when available. |
| `sidekick --start-on-boot` or `sidekick startup boot` | Start headlessly at each system boot, before desktop login. Requires administrator approval. |
| `sidekick startup headless` or `sidekick startup tray` | Start at desktop login, either without a tray or with one. |
| `sidekick startup off` | Disable automatic startup for this profile. A running agent stays up. |
| `sidekick disconnect` | Clear local pairing and delete the saved credential. [Revoke the pairing](#revoke-disconnect-or-pair-again) in Home Assistant if it is no longer needed. |

Add `--json` to lifecycle and configuration commands for machine-readable status. The tray and headless modes apply CLI changes immediately over a local Unix socket or Windows named pipe restricted to the same OS account. No inbound network port is opened. When Sidekick is stopped, configuration commands save settings and exit. To switch from tray to daemon, choose **Quit** in the tray first. Finish or cancel any pairing in progress before stopping or restarting.

Use `--config-dir PATH` on every invocation to isolate a profile, including startup registration. For example, `sidekick --config-dir ~/sidekick-server --start-on-boot` records that directory for future boots. If you already manage Sidekick with a service supervisor, use `sidekick --foreground`.

### Start before login

Run `sidekick --start-on-boot` once from the executable’s permanent location. Sidekick registers a headless job under your OS account starting with the next boot. Use `sidekick start` to run it now. Changing startup modes leaves the current process alone and replaces the previous mode for that profile. Each account has one boot job and one desktop login entry. Run `sidekick startup off` with the original executable and profile before moving either.

- **macOS** uses a [LaunchDaemon](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html). Run Sidekick as your regular user. It requests `sudo` for registration. The [login Keychain](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains) may be inaccessible to the daemon. For unattended connections, [pair with file storage](#pairing-a-mac-over-ssh) if you accept an unencrypted credential file. Sidekick never switches storage automatically.
- **Linux** uses a [systemd system service](https://man7.org/linux/man-pages/man5/systemd.service.5.html). Run Sidekick as your regular user. It requests `sudo` to install and enable the unit or to remove it.
- **Windows** uses a [Task Scheduler boot trigger](https://learn.microsoft.com/en-us/windows/win32/taskschd/boottrigger). Use an administrator terminal under the paired account. Windows prompts for that account’s password when creating the task. The task runs with standard user privileges.

The executable and profile must be available at boot. Disk encryption may require unlocking the computer first. Audio and shutdown controls can depend on a desktop session or OS permissions.

### Pairing a Mac over SSH

Sidekick tries **macOS Keychain** first. If Keychain is locked before pairing or rejects the save after approval, Sidekick asks whether to use an unencrypted file. The prompt appears in the terminal or settings window that started pairing, even if the daemon is already running. Choose **Use file** or type `yes` to accept. Pressing Enter, closing the prompt, or letting it expire declines. No file is created without consent.

To keep using Keychain, run `security unlock-keychain` in the SSH session and enter the password at the macOS prompt. Sidekick checks the lock state before submitting the code. If the previous attempt reached Home Assistant approval, get a fresh code. See [Apple’s guidance on SSH and Keychain access](https://developer.apple.com/forums/thread/724013).

Piped or unattended pairing cannot confirm a fallback. To opt into file storage explicitly, use the following commands.

```sh
sidekick pair https://ha.example.com:8123 --credential-store file
sidekick start
```

**File storage saves the device token unencrypted on disk.** The credentials directory is private to your account (`0700`) and the token file is owner-readable and writable (`0600`). Protect the profile and its backups.

The pairing remembers its storage choice across restarts. Check it with `sidekick status`. A locked Keychain during reconnect never triggers a switch to file storage. To change stores, use **Reconfigure** in Home Assistant and pair again. To return to Keychain, make sure it’s unlocked and run the normal pairing command.

## Desktop apps and startup

| Platform | Package | Installation |
| --- | --- | --- |
| macOS 11+ Intel/Apple Silicon | Universal `.dmg` / `.app.zip` | Drag Sidekick to Applications and launch it. The S icon appears in the menu bar. |
| Windows 10/11 x64 | Standalone `.exe` | Save the executable in a permanent directory and run it. No installation is required. |
| Linux x64, glibc 2.35+ | `.deb` / `.tar.gz` | Install the Debian package, or extract the tarball and run `./install.sh` for a per-user install. |

The tray has Connection settings, Start at login, individual sensor and control permissions, and Quit. Start at login is opt-in and uses a per-user LaunchAgent, Windows Run entry, or XDG autostart file. It starts in a desktop login session. On launch, settings appear only if the computer has not been paired. Paired computers start with settings hidden. Use Connection settings from the tray to open them. Moving an app requires re-enabling startup from its new location. Quit stops the current process without removing the login preference.

Settings use a native desktop window rendered by egui/eframe, with shared Rust UI code on all three platforms. Rendering uses wgpu with Metal on macOS, DirectX 12 on Windows, and Vulkan on Linux. There is no web server, browser, or webview. Closing settings hides the window while Sidekick keeps running in the tray; Connection settings reopens it. Pairing runs asynchronously so the window stays responsive. Startup can also be configured in the window.

Standalone apps need no Rust or Python installation. macOS uses OS frameworks; Windows uses system APIs (MSVC CI builds statically link the CRT); Linux uses the desktop's D-Bus/X11/Wayland facilities. The Linux settings window requires a Vulkan loader and a working Vulkan driver (for example, `libvulkan1` and `mesa-vulkan-drivers` on Debian/Ubuntu). Linux tray support requires a StatusNotifierItem host, such as KDE or an AppIndicator extension on GNOME. A headless mode is also available.

Shutdown uses Windows shutdown.exe, macOS System Events, or systemctl poweroff on Linux. It does not elevate privileges or install a privileged helper. macOS may request Automation permission; Linux requires systemd and local power-management authorization. A failed OS command reports an error to HASS. Requests expire after ten seconds and are never replayed on reconnect; severely skewed clocks are rejected. A machine may power off before its acknowledgement arrives, so HASS may report an unknown outcome.

Speaker mute controls the default playback output, never the microphone or volume level. The permission also exposes its current mute state, updated through system notifications and immediately after an action. macOS uses CoreAudio property listeners; Windows uses endpoint-volume and default-device callbacks. Linux uses a persistent `pw-dump --monitor` stream with `wpctl` (PipeWire/WirePlumber), or `pactl subscribe` (PulseAudio or PipeWire's PulseAudio compatibility service). Linux needs `wpctl` plus `pw-dump`, or `pactl`. A healthy audio subscription is never polled. Subscription failures clear the mute state and retry with backoff; default-output changes reattach the native listeners. Disabling audio sharing detaches its subscription. Outputs without mute support or a working audio session appear unavailable. Audio permission defaults to off.

## CPU and GPU temperatures

Enable **CPU temperature** and **GPU temperature** independently of usage sharing. Settings shows each available reading in °C. Sidekick requests a fresh sample when you enable a sensor and then samples every five seconds by default. With multiple processors or GPUs, each entity reports the hottest available primary reading of its kind. Individual sensor names and hardware identifiers stay on the computer.

| Platform | Where readings come from |
| --- | --- |
| macOS | AppleSMC core and GPU cluster sensors on Apple silicon, or supported CPU and GPU die sensors on Intel Macs. Keys vary by model and OS version. |
| Windows | GPU temperatures from compatible WDDM drivers. CPU temperatures require a running monitor that publishes compatible WMI sensors, such as Open Hardware Monitor or a WMI-enabled version of Libre Hardware Monitor. |
| Linux | Kernel `hwmon` sensors, recognized CPU thermal zones, and NVIDIA’s NVML library when available with the proprietary driver. |

Sidekick installs no drivers and requests no extra privileges. A missing, unreadable, or disabled sensor shows **Unavailable** in Home Assistant. Other sensors keep working. Once readings return, the same entity resumes updating.

Update both the desktop app and the integration, then restart Home Assistant to enable these entities on a paired computer. Existing pairings still work. Home Assistant handles unit conversion and retains measurements in History according to your Recorder settings. Sidekick stores no temperature history locally.

## Revoke, disconnect, or pair again

- In HASS's integration options, **Revoke this computer's pairing** immediately disconnects it and invalidates its credential. Removing its config entry also rejects future connections.
- Use HASS's **Reconfigure** action to generate a new pairing code for the same computer. The persistent device UUID must match, preserving existing entities.
- Sidekick's **Disconnect** clears its saved local enrollment and credential. Revoke the old pairing in HASS if it is no longer needed.
- To remove Sidekick, run `sidekick startup off` for any registered profile and quit the tray or run `sidekick stop`. Delete the Windows executable or macOS app, or run `~/.local/share/host-agent/uninstall.sh` for a per-user Linux install (adjust for XDG_DATA_HOME). User settings are retained.

## Authentication and credentials

Pairing uses an 80-bit random one-time code, five-minute expiry, one atomic claimant, administrator confirmation, and an acknowledgement after credentials are saved. Pending sockets and attempts are bounded. Codes are invalid after HASS restart, cancellation, or use; interrupted enrollment can require a fresh code. User approval is protected by Home Assistant's existing administrator-only config-flow API.

HASS generates a random 256-bit device credential using Python secrets. Only its SHA-256 hash is retained in the config entry; raw credentials and pairing codes are not logged. Credentials authenticate a single device on a dedicated integration endpoint and grant no general HASS API access. Windows uses Credential Manager. macOS uses Keychain by default. Linux and [Macs explicitly paired with file storage](#pairing-a-mac-over-ssh) use owner-only files. The enrollment in config JSON records the credential reference, any explicit storage choice, HASS URL and instance ID.

Production device connections always use WSS, system-trusted roots, and normal hostname verification. Revocation closes active sessions; invalid credentials stop retrying until re-pairing. Incoming snapshots and action results have size, schema, and device-identity checks. Shutdown and mute/unmute are allowlisted and checked locally on every invocation. Native WebSocket libraries and TLS implement the transport; no custom cryptography is used.

Rust denies `unsafe` code by default across workspace crates, tests, and examples. The shared core additionally forbids it, so it cannot opt out. Explicit lint exceptions are limited to native audio and temperature adapters, the macOS Keychain lock check, Windows Credential Manager, Task Scheduler, account identity, named pipe security, and Windows process, console and error-dialog calls. Clippy requires each unsafe block to explain its safety invariants with a `// SAFETY:` comment. Dependencies have their own safety policies.

## Architecture

```text
crates/agent-core/
  audio.rs          coalesced notifications and subscription lifetimes
  config.rs         stable identity, exposure policy, enrollment reference
  credentials.rs    pluggable secret-storage interface and private-file fallback
  connection.rs     outbound pairing, credential handoff, push, reconnect
  service.rs        provider interfaces, permission checks, action deduplication
  protocol.rs       snapshot and action DTOs
crates/agent/
  cli.rs            commands, hidden pairing prompt and status output
  daemon.rs         per-profile startup, readiness, restart and shutdown
  control.rs        live configuration, pairing prompts and local control
  control/          same-user Unix socket and Windows named pipe adapters
  credentials.rs    Keychain, Credential Manager and private file storage
  settings.rs       native settings, pairing, permissions, startup
  tray.rs           native tray and startup controls
  startup.rs        per-user OS login registration
  startup/boot.rs   CLI boot registration and switching between startup modes
  startup/boot/     native system jobs for macOS, Linux and Windows
  metrics.rs        shared CPU/RAM and temperature sampling
  metrics/          temperature selection and native sensor adapters
  power.rs          OS-specific shutdown behind PowerControl
  audio.rs          shared audio adapter and native worker lifetime
  audio/            native callbacks and Linux event stream adapters
custom_components/sidekick/
  pairing.py        HASS HTTP views, enrollment and device sessions
  config_flow.py    pairing, confirmation, re-pairing, revocation options
  coordinator.py    incoming push state and availability
  sensor.py         CPU/RAM usage and CPU/GPU temperature entities
  binary_sensor.py  connection diagnostic
  button.py         permitted shutdown requests
  switch.py         permission-aware playback mute switch
```

HASS reuses its HTTP listener and aiohttp WebSockets. `/api/sidekick/pair` accepts only pairing traffic; `/api/sidekick/ws` authenticates device credentials before upgrade using Authorization and X-Sidekick-Device headers. The first authenticated message identifies the HASS instance, followed by a complete snapshot from Sidekick. Messages and action responses are bounded at 4 KiB. Snapshots are pushed every five seconds by default, and immediately when exposure or mute state changes. CPU requires a warmup sample.

Ping/pong checks run every 15 seconds; silent peers time out. Sidekick reconnects with exponential delays capped at 60 seconds and sends a fresh snapshot. Action IDs, expiration, up to four workers per connection, and local permission checks prevent automatic replay or delayed shutdown. HASS never polls for metrics or opens a connection to a desktop.

Settings are stored in the OS per-user application config directory. For portable/headless operation or isolated tests, pass `--config-dir PATH`.

## Build, test, and package

The integration tests use the [official Home Assistant pytest plugin](https://contributors.home-assistant.io/marketplace/guides/testing/) and require Python 3.14.2 or newer. The `uv sync` command below sets up Python 3.14 for development.

```sh
cargo build --workspace --locked
cargo build -p host-agent-core --example test_agent --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all --check
uv sync --locked --python 3.14
uv pip check
uv run --locked ruff check custom_components tests scripts
uv run --locked ruff format --check custom_components tests scripts
uv run --locked pytest -q
```

CLI tests exercise daemon startup and restart, concurrent commands, isolated profiles, login modes, pairing cancellation, consent prompts and TLS verification. Boot tests inspect the generated system jobs and simulate mode changes and denied approval without registering a real job. On macOS and Linux, the tests pair with private temporary credential files, verify permissions, roll back failed re-pairing, and reconnect from a fresh headless process.

The test agent is a loopback-only test harness with deterministic metrics and harmless fake power and audio backends. Tests cover the real Rust client and HASS pairing/config-flow/entity lifecycle, TLS trust and rejection, native pairing input validation, audio permissions and state, approval failures, expired/reused codes, wrong-device credentials, reconnects, revocation, and stale actions. Audio tests cover event delivery without metrics ticks, permission changes, stale in-flight reads, device rebinding, stream failure/recovery, and Linux event filtering. No test requests a real OS shutdown, changes host audio, or modifies the user's startup settings.

For a read-only temperature check, run `cargo test -p sidekick --bin sidekick native_temperatures -- --ignored --nocapture`. This checks CPU and GPU sensors separately and together without changing settings or sending readings to Home Assistant.

For an opt-in GPU smoke check, run `cargo test -p sidekick --test render -- --ignored --nocapture` on a machine with a working graphics backend. It renders an egui frame into an offscreen texture without opening a window or changing settings. This check is skipped by the default test suite because CI runners may not have a GPU.

For a read-only native audio check, run `cargo run -p sidekick --example audio_watch -- 30` and change mute using your keyboard or system settings. It prints subscription updates and detaches after 30 seconds; it never changes audio itself.

Run `cargo run -p sidekick -- --tray` for the tray or `cargo run -p sidekick -- --help` for [command-line setup](#command-line-and-headless-setup). The release workflow builds native desktop packages on macOS, Windows, and Linux. Package generation works with Python 3.11 or later. To package a native Apple Silicon build, run `python3 scripts/package.py --platform macos --arch aarch64 --binary target/release/sidekick`. Universal macOS builds additionally take `--arch universal --second-binary <intel-binary>`; Linux packaging needs dpkg-deb. Windows packaging copies the standalone executable and includes the license as a separate release asset. Outputs, integration ZIP, licenses, and checksums are in dist/.

Local macOS apps are ad-hoc signed; public distribution requires Developer ID signing/notarization. The packager supports `--sign-identity` and `--notary-profile`. Windows executables are unsigned until signed with your certificate. Pushing a version tag such as `v0.2.5` publishes a GitHub release after all platform package builds succeed. The tag must match the workspace version in `Cargo.toml`. Release notes list commit messages since the nearest reachable version tag, with commit and comparison links; the first release includes the full history. Tags with a prerelease suffix are marked as prereleases. Desktop downloads, the Home Assistant integration ZIP, licenses, and checksums are attached. Manual workflow runs build artifacts without publishing a release. Native GUI/startup and real shutdown/audio acceptance still require each target OS.

## License

Sidekick is licensed under the [Apache License 2.0](LICENSE). Third-party dependencies retain their own licenses.
