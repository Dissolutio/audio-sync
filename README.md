# Audio Sync

A Tauri v2 tray application that mixes audio from up to four Linux laptops into
one Host's output. Bluetooth headphones stay paired **only to the Host**.
Senders capture desktop audio natively; no browser capture or Bluetooth handoff
is involved.

## Platform and prerequisites

Currently supports **Linux with PulseAudio or PipeWire's `pipewire-pulse` service**.
Windows, macOS, Android capture, and WAN transport are not implemented.
Both laptops need `pactl`, `parec`, and `paplay` (`pulseaudio-utils` on Debian/Ubuntu),
and Opus (`libopus0`). A tray implementation is required for background controls;
GNOME may need the AppIndicator extension. The window also provides ON/OFF.

Development requires Node.js/npm, Rust, and the
[Tauri Linux prerequisites](https://v2.tauri.app/start/prerequisites/#linux).
For Ubuntu 24.04:

```sh
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf libopus-dev pulseaudio-utils
npm ci
npm run tauri dev
```

Run these commands from the repository root. `npm run tauri build` creates native
packages. AppImages still require the audio utilities and a running audio server.
A normal launch starts OFF. Login autostart turns ON using saved settings.
The application does not request microphone access.

### Pop!_OS 22.04 / Ubuntu 22.04

On both laptops, enable the Ubuntu Universe and updates repositories, then install
the [Tauri v2 Linux prerequisites](https://v2.tauri.app/start/prerequisites/#linux)
and audio dependencies:

```sh
sudo apt update
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf libopus-dev \
  pulseaudio-utils curl wget file libssl-dev libxdo-dev
```

Install **Rust 1.88 or newer** using [rustup](https://rustup.rs/); 22.04's apt
`rustc` is too old for this project's 2024 edition, `as_chunks`, and let-chains.
Install **Node.js 18 or newer** (with npm) using
[nvm](https://github.com/nvm-sh/nvm#installing-and-updating) or
[NodeSource](https://github.com/nodesource/distributions#installation-instructions);
22.04's default apt Node.js is version 12, too old for `@tauri-apps/cli` v2.
Open a new shell if needed, check `rustc --version` and `node --version`, then
run `npm ci` and `npm run tauri dev` from the repository
root.

The 22.04 `pulseaudio-utils` package (15.99.1) supports `pactl --format=json`
and `pactl get-default-sink`, and works with PipeWire's `pipewire-pulse`. If no
tray icon appears on Pop's GNOME shell, install
`gnome-shell-extension-appindicator` and enable the AppIndicator extension in
GNOME Extensions (log out and back in if needed).

Pop!_OS ships with `ufw` inactive; check with `sudo ufw status`. If enabled,
allow UDP 45873 for discovery, including multicast to `239.255.73.21`, and
dynamic unicast UDP ports in both directions between the trusted LAN laptops.
Do not open these ports to the Internet. See the transport notes below for
multicast restrictions and the direct-address fallback.

## Recommended two-laptop setup

Use the laptop paired with the earbuds as the permanent **Host** and the other
laptop as the **Sender**. While streaming, the Sender's normally routed audio
is redirected to the Host, so its speakers are silent; applications pinned to
other outputs are not automatically moved. The Sender rides out Host network drops
of up to about 15 seconds; if the Host really goes away, the Sender's speakers
come back after about 15 seconds.

## Use

1. On the Host, select **Host**, generate a pairing key, and turn ON. Pair your
   headphones and select them as the system output when ready.
2. Securely copy the key to each Sender on the same LAN. Select **Sender**, enter
   that key, and turn ON. Use one Host per pairing key.
3. Sender audio moves to an app-owned virtual sink; its monitor is encoded as Opus
   and sent to the discovered Host. Existing streams on the Sender's default output
   and newly started default-output streams are routed automatically. Applications
   pinned to other outputs must be moved in system audio settings.
4. The Host mixes remote streams into the current default output alongside local audio.
   Use system/app volume controls to balance sources. Remote sound is never captured
   on the Host, avoiding a feedback loop. The Host retries playback if the output
   disappears, without disconnecting Senders; the audio server/session manager must
   move existing streams when the default output changes.
5. **OFF** kills audio subprocesses, joins workers, closes audio/discovery sockets,
   moves Sender streams back, restores its original default output, and unloads its
   virtual sink. No audio/network workers or sockets remain while OFF. It does not
   disconnect your headphones. A default output manually changed during streaming
   is not overwritten.

Closing the window hides it to the tray; it does **not** mean OFF. The tray remains
available while the window is hidden, and its toggle uses the last configured
settings. Use **Save settings** to make the role and Host address available after
restart. Settings and the pairing key are saved on this device whenever you save
settings or turn ON. **Forget saved key** deletes the stored pairing key. Saved
settings are local to this device and are not written to browser storage or logs.
They live in `$XDG_CONFIG_HOME/audio-sync/config.json`, falling back to
`$HOME/.config/audio-sync/config.json` when `XDG_CONFIG_HOME` is unset or not
absolute. The app's settings directory has mode `0700` and the file has mode
`0600`. The pairing key is stored in plaintext, not encrypted: these permissions
protect it from other local users, but not processes running as your user or root.

Enable **Start on login and turn ON automatically** to launch the app into the tray
at login and turn ON using its saved role, pairing key, and Host address. Save valid
settings first; if a valid saved configuration is unavailable, setup opens instead.
**Quit** restores routing before exiting. A normal launch without login autostart
starts OFF, and the tray toggle can reuse the saved configuration.

If Sender routing cannot be restored, reconnect an output and use **OFF / restore
audio**. Failures are shown in the window, and incomplete cleanup remains retryable. If the app or
audio server crashes, the next launch reconciles its private recovery journal
under `$XDG_RUNTIME_DIR/audio-sync/` before starting a new session. An abrupt kill
can leave Sender routing changed until that restart; a machine reboot clears
runtime state. Do not delete the journal while recovery is pending.

### Spotify Connect

Run the Spotify desktop client on the **Host** and select that laptop from
**Spotify → Devices / Connect** on Android. Spotify plays locally on the Host
and is mixed with incoming laptop audio by its audio server. Android is only a
remote controller: nothing tries to capture Spotify on the phone or bypass
Android capture policy. Spotify login, Connect availability, and any subscription
requirements belong to the Spotify client, not this application.

## Transport, latency, and security

- IPv4 multicast discovery uses `239.255.73.21:45873/UDP`, TTL 1. The Host answers
  from port 45873 and receives audio there; the Sender uses a dynamically assigned
  unicast UDP port. Replying from the queried port lets a Sender behind a NAT or
  travel router connect. Allow these only on your trusted LAN;
  guest Wi-Fi isolation, multicast filtering, VPNs, or firewalls can block discovery.
  The system chooses the multicast interface. If multicast is blocked, enter the
  Host's current LAN IPv4 address in the optional Sender field; discovery queries
  then go directly to that address instead. No IP addresses are hardcoded.
- Discovery runs only while ON. A Sender routes audio only after an authenticated
  Host answers its fresh discovery challenge. Missing acknowledgements for 15
  seconds stop capture and restore normal Sender audio. While still ON, the Sender
  keeps searching and automatically reroutes and resumes streaming when an
  authenticated Host becomes available again. Use OFF to stop searching.
- A generated 256-bit shared key protects discovery and audio with
  XChaCha20-Poly1305. Random per-session IDs and monotonic counters provide unique
  nonces; audio is bound to the current Host session, with a replay window per
  Sender. Keys authorize every member of that group: share only with trusted
  devices, use a fresh key to revoke one, and do not use short passwords or PINs.
- Packets are capped below 1400 bytes. The mixer caps peers at four and bounds
  ingress and per-stream jitter queues. Frames are 10 ms, 48 kHz stereo Opus at
  128 kbit/s. An adaptive jitter buffer (see Latency expectations), Opus loss
  concealment, and bounded trimming/rebuffering handle jitter and clock drift. Mixing
  saturates rather than wrapping on overload; reduce source volumes if it clips.
- Host playback is paced by the output, not a system-clock timer. Its Linux pipe is
  limited to 4096 bytes (about 21.3 ms at 48 kHz stereo s16), and `paplay` requests
  30 ms server latency. One additional 10 ms frame can be in the mixer while a write
  blocks. The encoded ingress queue holds 128 frames and each peer's jitter buffer
  at most 300 ms; beyond that the oldest audio is dropped.
  These limits exclude audio-server/device buffers, including Bluetooth buffering,
  which are controlled by the system. The player is removed after 250 ms without
  received frames, allowing the sink to idle. Host playback requires a Linux kernel
  that can create a 4096-byte pipe (normally a 4 KiB page size); on systems with
  larger minimum pipe sizes it waits for output instead of allowing extra buffering.
- The target is roughly **30–180 ms of network and buffering latency** (see Latency
  expectations), not a guarantee. OS buffering,
  Wi-Fi, and especially Bluetooth output add latency. Cross-device/sample-accurate
  synchronization and acoustic echo cancellation are not implemented. Hardware
  latency and PipeWire compatibility need testing on your actual devices.

### Trusted networks and the firewall

The Host opens UDP 45873 only on networks you have trusted. A network is recognised
by the hardware (MAC) address of its router, read from `/proc` without special
permissions, so it works for Wi-Fi and wired networks. On any other network (hotel,
café, a friend's Wi-Fi) the Host stays ON but paused, with nothing listening, and the
window shows **Trust this network**. Networks are shown by the name you know: the
Wi-Fi name (for example `Wi-Fi “Beryl-7”`), or for a cable the NetworkManager
connection name (for example `Wired “Wired connection 1”`), with the router's address.
The name is for display only; trust is still decided by the router, so trusting a
travel router once covers both its Wi-Fi and its wired ports. If the laptop moves to another network while
listening, the Host closes the port within a few seconds. Trusted networks can be
forgotten, or the check turned off with "Let the Host listen on any network". A
network without a router (for example a direct cable between the laptops) can't be
identified, so it needs that option. Senders are not restricted. Someone on a hostile
network can imitate a router's MAC; even then, every packet is still authenticated
by the pairing key.

For defence in depth you can also enable the firewall once (the app shows these
commands with your network filled in, under "Trusted networks"). Pop!_OS ships `ufw`
inactive. Enabling it with a default deny also blocks other incoming services, such as
SSH, unless you allow them:

```sh
sudo ufw default deny incoming
sudo ufw default allow outgoing
sudo ufw allow from 192.168.1.0/24 to any port 45873 proto udp  # your network
sudo ufw enable
```

The app doesn't manage the firewall itself, because that requires root.

### Latency expectations

The Host favours continuous audio over the lowest latency. Each Sender stream has an
adaptive jitter buffer that starts at 60 ms, grows after any underrun, and trims
surplus delay when the network is calm, within 40–300 ms. Expect roughly
**30–60 ms** of buffering on a wired or quiet network and **100–180 ms** on busy or
power-saving Wi-Fi, plus approximately **150–250 ms** for Bose QuietComfort Earbuds
over Bluetooth A2DP. The Bluetooth delay also applies to the Host's own audio; the
Sender adds the network delay on top, so video played on the Sender may have a
lip-sync offset.

While ON, the status line shows the current buffer and the share of audio lost over
the last few seconds (for example `buffer 80 ms · 0.2% lost`). On the Host, loss is
audio concealed or skipped; on the Sender, captured audio dropped before encoding.
Sustained loss above about 1% on the Host usually points to Wi-Fi power saving or
congestion. Wi-Fi power saving delivers packets in bursts about every 100 ms, which
forces a deeper buffer. To check it on a Host using Wi-Fi, run
`iw dev <interface> get power_save` (the interface name is in `ip route`). It can be
turned off until the next reboot with `sudo iw dev <interface> set power_save off`.

## Validation

CI (`.github/workflows/ci.yml`) runs all of the checks below on every pull request
and push to `main`, on Ubuntu 22.04 (the base of Pop!_OS 22.04), including the
hardware-dependent tests in a disposable PulseAudio session. `Cargo.lock` and
`package-lock.json` are committed so local builds and CI use the same dependency
versions; use `npm ci` and `cargo ... --locked` to keep it that way.

```sh
npm run check
npm test
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo check --manifest-path src-tauri/Cargo.toml
```

Core tests do not require a display or audio server (but need the Opus build
dependency). Hardware-dependent tests are ignored by default. In a **disposable
PulseAudio session**, select a test output and run:

```sh
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features \
  -- --ignored --test-threads=1
```

These tests change audio routing temporarily, exercise authenticated discovery
over loopback and real Opus capture/playback, and verify OFF and disconnection
recovery. Do not run them over an active Audio Sync session. Cross-machine multicast,
PipeWire, and physical/Bluetooth latency need separate hardware validation.
