#!/usr/bin/env bash
# Generic Linux installer for oaat-alsa-driver (libasound_module_pcm_oaat.so)
set -euo pipefail

SO_PATH="${1:-target/release/libasound_module_pcm_oaat.so}"
if [ ! -f "$SO_PATH" ]; then
    echo "ERROR: Built library not found at '$SO_PATH'. Run 'cargo build --release' first." >&2
    exit 1
fi

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: Please run as root (e.g. sudo $0)." >&2
    exit 1
fi

# Detect distro ALSA plugin directory (Arch: /usr/lib/alsa-lib, Debian/Ubuntu: /usr/lib/<arch>-linux-gnu/alsa-lib)
detect_alsa_plugin_dir() {
    for d in \
        /usr/lib/x86_64-linux-gnu/alsa-lib \
        /usr/lib/aarch64-linux-gnu/alsa-lib \
        /usr/lib/arm-linux-gnueabihf/alsa-lib \
        /usr/lib64/alsa-lib \
        /usr/lib/alsa-lib; do
        if [ -d "$d" ]; then
            echo "$d"
            return 0
        fi
    done
    local libasound
    libasound="$(ldconfig -p 2>/dev/null | awk '/libasound\.so\.2 /{print $NF; exit}')"
    if [ -n "$libasound" ]; then
        echo "$(dirname "$libasound")/alsa-lib"
        return 0
    fi
    echo "/usr/lib/alsa-lib"
}

PLUGIN_DIR="$(detect_alsa_plugin_dir)"
mkdir -p "$PLUGIN_DIR"
install -m 755 "$SO_PATH" "$PLUGIN_DIR/libasound_module_pcm_oaat.so"
echo "Installed plugin: $PLUGIN_DIR/libasound_module_pcm_oaat.so"

if [ ! -f /etc/oaat-alsa-driver.toml ] && [ -f config/oaat-alsa-driver.toml.example ]; then
    install -m 644 config/oaat-alsa-driver.toml.example /etc/oaat-alsa-driver.toml
    echo "Installed default config: /etc/oaat-alsa-driver.toml"
fi

echo ""
echo "Next steps:"
echo "  1) For standard ALSA apps (aplay, MPD, Squeezelite): add config/asound.conf.example to /etc/asound.conf"
echo "  2) For Roon Server (systemd): run 'sudo systemctl edit roonserver' and add:"
echo "       [Service]"
echo "       Environment=\"OAAT_DRIVER_CONFIG=/etc/oaat-alsa-driver.toml\""
echo "       Environment=\"LD_PRELOAD=$PLUGIN_DIR/libasound_module_pcm_oaat.so\""
echo "     Then restart Roon Server: sudo systemctl restart roonserver"
