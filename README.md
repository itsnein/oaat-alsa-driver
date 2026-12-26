# oaat-alsa-driver

A pure-Rust **OAAT (Open Advanced Audio Transport)** virtual ALSA host driver for Linux — turning remote [`Tune-Audio/oaat`](https://github.com/Tune-Audio/oaat) (`tune-bridge`) network audio endpoints into native ALSA playback devices for **Roon Server (`RAATServer`)** and standard Linux ALSA players.

> **Hardware Validation:** Validated end-to-end with **Roon Server (`RAATServer`)** on an **Arch-Linux / Linux Gustard S26** (`x86_64`) streaming bit-perfect PCM and Native DSD over LAN to a Gustard R30 running `tune-bridge v0.2.9`, as well as automated `x86_64` Linux `libasound2` + `aplay` + `oaat-endpoint` integration tests.

---

## Why We Built This Driver

[OAAT (Open Advanced Audio Transport)](https://github.com/Tune-Audio/oaat) is an open-source (Apache-2.0, Rust) bit-perfect network audio protocol supporting PCM up to 768 kHz / 32-bit, Native DSD up to DSD512, PTP-inspired sub-millisecond clock synchronization, and XOR Forward Error Correction (FEC). Unlike proprietary network audio transports such as Diretta:
- It runs over standard IPv4 LANs (works even on embedded kernels built with `CONFIG_IPV6=n`).
- Its endpoint daemon (`tune-bridge`) is tiny, open-source, and free of runtime overhead or per-device licensing.

However, the OAAT ecosystem only shipped **endpoints** (`tune-bridge`) and an embeddable Rust controller crate (`oaat-controller`) for music servers like Tune — **there was no Linux virtual ALSA host driver** allowing existing Linux players (especially **Roon Server**) to output to OAAT endpoints as if they were local DACs.

Making this work cleanly with **Roon Server (`RAATServer`)** required solving two Linux ALSA constraints:
1. **Roon `RAATServer` ignores `/etc/asound.conf` virtual PCM plugins:** `libraatmanager.so` enumerates ALSA devices exclusively via `snd_card_next()` + `snd_ctl_open("hw:<N>")` on a 2-second refresh loop and opens `hw:CARD=<id>,DEV=0`.
2. **Kernel loopback (`snd-aloop`) is not viable on many audiophile Linux builds:** Minimal/RT kernels often omit `CONFIG_SND_ALOOP`, and `snd-aloop` caps sample rates at 192 kHz without Native DSD support.

`oaat-alsa-driver` solves both in a single pure-Rust shared library (`libasound_module_pcm_oaat.so`) with **no kernel module required**:
- **ALSA `ioplug` PCM engine:** Uses `libasound`'s official external I/O plugin API (`snd_pcm_ioplug_create`) driven by `timerfd` + `CLOCK_MONOTONIC` — sharing the **exact same monotonic clock** as OAAT's `ClockResponder` and packet PTS timestamps (`0.000 ppm` drift between ALSA pacing and the OAAT controller clock).
- **`RAATServer`-scoped virtual card enumerator:** When preloaded into Roon Server (`LD_PRELOAD`), it activates **only** inside `RAATServer` (checked via `/proc/self/comm`), leaves physical USB/I2S/PCI cards (`0..99`) completely untouched, and dynamically hot-plugs each live mDNS-discovered or configured remote OAAT endpoint as a separate virtual ALSA hardware card (`100+`).
- **Automatic endpoint presence (hide when offline):** Virtual ALSA cards are exposed to Roon **only while their target endpoint is online**. When an OAAT receiver stops (mDNS goodbye) or powers off (two consecutive 5-second idle reachability checks fail), the virtual card is hidden immediately so Roon removes it (`LOST`) until the endpoint returns—never probing while a stream is actively playing.
- **Dual-mode support:** Also exports standard ALSA external plugin symbols (`_snd_pcm_oaat_open`) so `aplay`, MPD, Squeezelite, CamillaDSP, and other ALSA apps can use `pcm.oaat` directly without `LD_PRELOAD`.

---

## Architecture

```mermaid
flowchart LR
    subgraph Host["Linux Audio Server (Roon / MPD / ALSA)"]
        App["Roon RAATServer or ALSA App"]
        subgraph Driver["libasound_module_pcm_oaat.so (Pure Rust)"]
            Shim["ALSA Card/Ctl Shim\n(RAATServer-only LD_PRELOAD)"]
            Ioplug["ALSA ioplug PCM\n(timerfd + CLOCK_MONOTONIC)"]
            Worker["Tokio OAAT Worker\n(mDNS + ClockResponder + XOR FEC + UDP PTS)"]
        end
    end
    subgraph Endpoint["Remote OAAT Endpoint (e.g. Raspberry Pi / Streamer)"]
        TB["tune-bridge (v0.2.9)"]
        DAC["DAC (ALSA hw:0,0)"]
    end

    App -->|"hw:CARD=OAAT...,DEV=0 or pcm.oaat"| Shim
    Shim --> Ioplug
    Ioplug -->|"Bounded channel"| Worker
    Worker -->|"TCP Control + UDP PTS Audio + ClockSync"| TB
    TB --> DAC
```

### Supported Audio Formats
| ALSA Format | OAAT Wire Format | Notes |
| :--- | :--- | :--- |
| `S16_LE` | `PCM_S16LE` | Bit-perfect, 44.1 kHz – 768 kHz |
| `S24_LE` / `S24_3LE` | `PCM_S24LE` | Bit-perfect packed 3-byte 24-bit (25% lower network bandwidth) |
| `S32_LE` | `PCM_S32LE` | Bit-perfect, 44.1 kHz – 768 kHz |
| `DSD_U32_BE` / `DSD_U32_LE` | `DSD_U32LE` | Native DSD64 – DSD512 (auto-advertised when endpoint has `--dsd` enabled) |

- **MTU-safe packets:** `1344`-byte audio payloads (`1404` bytes on wire, divisible by every 16/24/32-bit and DSD stereo frame size) avoid IP fragmentation on standard `MTU 1500` Ethernet.
- **Optional XOR FEC & Max PCM Depth:** Defaults to `fec_group_size = 0` (`0%` overhead for wired Ethernet LAN; configurable to `16` [6.25%], `8` [12.5%], or `4` [25%, Wi-Fi]) and `max_pcm_bits = 32` (`24` caps PCM at packed 3-byte `PCM_S24LE` for `-25%` traffic while keeping Native DSD unaffected).

---

## Building From Source

### Prerequisites
- Rust toolchain (`1.89+`, Rust 2024 edition) — install via [rustup.rs](https://rustup.rs)
- ALSA development headers (`libasound2-dev` on Debian/Ubuntu/DietPi, `alsa-lib` on Arch Linux)

**Arch Linux:**
```bash
sudo pacman -S --needed base-devel alsa-lib pkgconf
```

**Debian / Ubuntu / DietPi / Raspberry Pi OS:**
```bash
sudo apt-get update && sudo apt-get install -y build-essential libasound2-dev pkg-config
```

### Compile & Test
```bash
git clone https://github.com/itsnein/oaat-alsa-driver.git
cd oaat-alsa-driver

# Run unit tests + end-to-end PCM 96kHz/24-bit & Native DSD64 OAAT protocol tests
cargo test

# Build optimized shared library -> target/release/libasound_module_pcm_oaat.so
cargo build --release
```

---

## Installation & Usage on Linux

### 1. Install the Library & Config
```bash
sudo ./scripts/install-linux.sh
```
This installs `libasound_module_pcm_oaat.so` into your distribution's ALSA plugin directory (`/usr/lib/alsa-lib` on Arch, `/usr/lib/<arch>-linux-gnu/alsa-lib` on Debian/Ubuntu) and creates `/etc/oaat-alsa-driver.toml`.

### 2. Using with Roon Server (`RAATServer`)

#### Option A: `systemd` (Arch Linux, Ubuntu, Debian, DietPi, Fedora)
Create a systemd drop-in override so the hook survives Roon Server auto-updates:

```bash
sudo systemctl edit roonserver
```

Add (adjust the `.so` path to match what `install-linux.sh` printed):
```ini
[Service]
Environment="OAAT_DRIVER_CONFIG=/etc/oaat-alsa-driver.toml"
Environment="LD_PRELOAD=/usr/lib/alsa-lib/libasound_module_pcm_oaat.so"
```

Reload and restart Roon Server:
```bash
sudo systemctl daemon-reload
sudo systemctl restart roonserver
```

#### Option B: SysV init / Custom Appliances (Buildroot, embedded Linux)
Export the two environment variables in `/etc/init.d/roonserver` (before launching `start.sh`):
```sh
export OAAT_DRIVER_CONFIG="/etc/oaat-alsa-driver.toml"
export LD_PRELOAD="/usr/lib/alsa-lib/libasound_module_pcm_oaat.so${LD_PRELOAD:+:$LD_PRELOAD}"
```

#### Enabling in Roon
1. Ensure your remote endpoint is running `tune-bridge` (add `--dsd` on the endpoint for Native DSD).
2. Open **Roon → Settings → Audio**.
3. Within ~2 seconds of mDNS discovery, your endpoint appears under **Connected to Core / This Server** as **`<Endpoint Name> (OAAT)`**.
4. Click **Enable** and configure **Fixed Volume** and **Native DSD** (or **DoP**) in Device Setup.

> **Tip:** By default `tune-bridge` advertises `pcm_max_rate = 192000` and `pcm_max_bits = 24` unless configured via its own `endpoint.toml` `[capabilities]` section (`pcm_max_rate = 768000`, `pcm_max_bits = 32`). `oaat-alsa-driver` dynamically mirrors whatever PCM and DSD limits the endpoint reports.

---

### 3. Using with Standard ALSA Apps (`aplay`, MPD, Squeezelite, CamillaDSP)

No `LD_PRELOAD` is needed! Append [config/asound.conf.example](config/asound.conf.example) to `/etc/asound.conf` (or `~/.asoundrc`):

```text
pcm.oaat {
    type oaat
    # Optional: target a specific endpoint instead of mDNS auto-discovery
    # target "192.168.1.50:9740"
    hint {
        show on
        description "OAAT Network Audio Output"
    }
}
```

Test with `aplay`:
```bash
aplay -D plug:oaat test.wav
```

Or configure **MPD** (`/etc/mpd.conf`):
```text
audio_output {
    type   "alsa"
    name   "OAAT Network DAC"
    device "oaat"
}
```

---

## Configuration Reference (`/etc/oaat-alsa-driver.toml`)

See [config/oaat-alsa-driver.toml.example](config/oaat-alsa-driver.toml.example):

| Option | Default | Description |
| :--- | :--- | :--- |
| `controller_name` | `<hostname> (OAAT ALSA)` | Controller display name shown on remote OAAT endpoints |
| `auto_discover` | `true` | Browse `_oaat._tcp.local.` via mDNS for automatic hot-plug |
| `exclude_local` | `true` | Ignore OAAT endpoints bound to this host's own IPv4 addresses |
| `play_delay_ms` | `250` | PTS lead time in milliseconds (`50..2000`) |
| `fec_group_size` | `0` | XOR FEC parity every N packets (`0` = off [wired LAN], `16` = 6.25%, `8` = 12.5%, `4` = 25% [Wi-Fi]; env `OAAT_FEC_GROUP_SIZE`) |
| `max_pcm_bits` | `32` | Max PCM bit depth advertised to ALSA (`32` = `S32_LE` default, `24` = packed 3-byte `PCM_S24LE` saving 25% traffic; env `OAAT_MAX_PCM_BITS`) |
| `log_file` | *(none)* | Optional diagnostic log path (overridable via `OAAT_DRIVER_LOG`) |
| `[[targets]]` | `[]` | Optional static endpoints (`name`, `addr = "IP:9740"`, optional `id`) |

---

## Troubleshooting & Diagnostics

1. **Test virtual card enumeration without restarting Roon:**
   ```bash
   OAAT_FORCE_SHIM=1 OAAT_DRIVER_CONFIG=/etc/oaat-alsa-driver.toml \
     LD_PRELOAD=/usr/lib/alsa-lib/libasound_module_pcm_oaat.so aplay -l
   ```
   You should see your physical cards (`card 0..`) plus discovered OAAT endpoints starting at `card 100`.
2. **Check the driver log:** Set `log_file = "/tmp/oaat-alsa-driver.log"` in `/etc/oaat-alsa-driver.toml` and inspect discovery, capability probing (`pcm_max_rate`, `dsd_max`), and stream starts.
3. **Check `RAATServer` logs:** Look for `[raatmanager/linux] FOUND id=hw:CARD=OAAT...,DEV=0` in `RAATServer_log.txt`.
4. **Firewall / VLANs:** Ensure UDP `5353` (mDNS), TCP `9740` (OAAT control), UDP `9742` (clock sync), and ephemeral UDP audio ports are allowed between host and endpoint — or pin the endpoint under `[[targets]]` if mDNS does not cross subnets.

---

## License & Attribution

Licensed under the **Apache License 2.0** (see [LICENSE](LICENSE)).  
Built on top of the open-source [`Tune-Audio/oaat`](https://github.com/Tune-Audio/oaat) protocol crates (`oaat-core`, `oaat-controller`) by Mozaik Labs (Apache-2.0).
