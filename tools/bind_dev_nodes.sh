#!/usr/bin/env bash
# Bind-mount nvidia_rs device nodes onto standard /dev/nvidia* paths so
# unmodified CUDA/NVML userspace tools (nvidia-smi, btop, llama.cpp, PyTorch)
# work system-wide without a per-process mount namespace.
#
# Refuses to run while stock nvidia.ko is loaded (safe for Dual-GPU hosts).
set -euo pipefail
PATH="$PATH:/usr/sbin:/sbin"

MODE="${1:---bind}"

bind_one() {
    local src="$1"
    local dst="$2"
    [ -c "$src" ] || return 0
    local src_dev
    src_dev=$(stat -Lc '%t:%T' "$src")
    if [ -L "$dst" ]; then
        # Always replace symlinks with real bind mounts: nvidia-ctk cdi generate skips symlinks (#158).
        rm -f "$dst"
    fi
    if mountpoint -q "$dst" 2>/dev/null; then
        local dst_dev
        dst_dev=$(stat -Lc '%t:%T' "$dst" 2>/dev/null || true)
        if [ "$dst_dev" = "$src_dev" ]; then
            return 0
        fi
        umount "$dst"
    fi
    local created_stub=0
    if [ ! -e "$dst" ]; then
        touch "$dst"
        created_stub=1
    fi
    if ! mount --bind "$src" "$dst"; then
        if [ "$created_stub" -eq 1 ]; then
            rm -f "$dst"
        fi
        return 1
    fi
}

unbind_one() {
    local dst="$1"
    if mountpoint -q "$dst" 2>/dev/null; then
        umount "$dst"
    fi
    # Clean up empty regular-file stub created by bind_one even if already unmounted
    # (never delete real char device nodes, symlinks, or non-empty files).
    if [ ! -L "$dst" ] && [ -f "$dst" ] && [ ! -s "$dst" ]; then
        rm -f "$dst"
    fi
}

is_compat_major195() {
    local p="$1"
    [ -c "$p" ] && ! mountpoint -q "$p" 2>/dev/null || return 1
    [ "$(stat -Lc '%t' "$p" 2>/dev/null || true)" = "c3" ]
}

stock_nvidia_loaded() {
    [ -d /sys/bus/pci/drivers/nvidia ] || return 1
    local drv_mod
    drv_mod=$(readlink -f /sys/bus/pci/drivers/nvidia/module 2>/dev/null || true)
    [ "${drv_mod##*/}" != "nvidia_rs" ]
}

stock_uvm_loaded() {
    awk '/^Character devices:/{c=1;next} /^Block devices:/{c=0} c && $2 == "nvidia-uvm" { found=1; exit } END { exit !found }' /proc/devices 2>/dev/null
}

case "$MODE" in
    --bind)
        if stock_nvidia_loaded; then
            echo "ABORT: stock NVIDIA kernel module (nvidia) is loaded; refusing to overwrite /dev/nvidia*." >&2
            exit 1
        fi
        if stock_uvm_loaded && [ ! -d /sys/module/nvidia_rs_uvm_bridge ]; then
            echo "ABORT: stock nvidia_uvm is loaded without nvidia_rs_uvm_bridge; refusing to overwrite /dev/nvidia*." >&2
            exit 1
        fi
        if [ -d /sys/module/nvidia_drm ] && [ ! -d /sys/module/nvidia_rs_modeset_bridge ]; then
            echo "ABORT: stock nvidia_drm is loaded without nvidia_rs_modeset_bridge; refusing to overwrite /dev/nvidia*." >&2
            exit 1
        fi
        if [ ! -c /dev/nvidia-rs-rmapi-ctl ]; then
            echo "ABORT: /dev/nvidia-rs-rmapi-ctl not found (is nvidia_rs loaded?)." >&2
            exit 1
        fi
        if [ ! -d /sys/module/nvidia ] && [ -f /usr/local/lib/nvdriver/nvidia.ko ]; then
            insmod /usr/local/lib/nvdriver/nvidia.ko || true
        fi
        if [ ! -d /sys/module/nvidia_uvm ] && [ -f /usr/local/lib/nvdriver/nvidia_uvm.ko ]; then
            insmod /usr/local/lib/nvdriver/nvidia_uvm.ko || true
        fi
        if ! is_compat_major195 /dev/nvidiactl; then
            bind_one /dev/nvidia-rs-rmapi-ctl /dev/nvidiactl
        fi
        if [ -c /dev/nvidia-rs-uvm ] && ! stock_uvm_loaded; then
            bind_one /dev/nvidia-rs-uvm /dev/nvidia-uvm
        fi
        for src in /dev/nvidia-rs-rmapi-gpu[0-9]*; do
            [ -c "$src" ] || continue
            idx="${src#/dev/nvidia-rs-rmapi-gpu}"
            if ! is_compat_major195 "/dev/nvidia${idx}"; then
                bind_one "$src" "/dev/nvidia${idx}"
            fi
        done
        if [ -c /dev/nvidia-rs-modeset ] && [ ! -d /sys/module/nvidia_modeset ]; then
            bind_one /dev/nvidia-rs-modeset /dev/nvidia-modeset
        elif [ -d /sys/module/nvidia_modeset ]; then
            if mountpoint -q /dev/nvidia-modeset 2>/dev/null; then
                umount /dev/nvidia-modeset
            fi
            if [ -L /dev/nvidia-modeset ] || { [ -e /dev/nvidia-modeset ] && [ "$(stat -Lc '%t:%T' /dev/nvidia-modeset 2>/dev/null || true)" != "c3:fe" ]; }; then
                rm -f /dev/nvidia-modeset
            fi
            if [ ! -c /dev/nvidia-modeset ]; then
                mknod -m 666 /dev/nvidia-modeset c 195 254
            else
                chmod 666 /dev/nvidia-modeset
            fi
            if [ -d /dev/char ]; then
                ln -sf ../nvidia-modeset /dev/char/195:254
            fi
        fi
        caps_major=$(awk '/^Character devices:/{c=1;next} /^Block devices:/{c=0} c && $2 == "nvidia-caps" { print $1; exit }' /proc/devices 2>/dev/null || true)
        if [ -n "$caps_major" ]; then
            mkdir -p -m 755 /dev/nvidia-caps
            for minor in 1 2 4323; do
                cap_node="/dev/nvidia-caps/nvidia-cap${minor}"
                if [ -L "$cap_node" ] || { [ -e "$cap_node" ] && [ ! -c "$cap_node" ]; }; then
                    rm -f "$cap_node"
                fi
                if [ -c "$cap_node" ]; then
                    cur_dev=$(stat -Lc '%t:%T' "$cap_node" 2>/dev/null || true)
                    want_dev=$(printf '%x:%x' "$caps_major" "$minor")
                    if [ "$cur_dev" != "$want_dev" ]; then
                        rm -f "$cap_node"
                    fi
                fi
                if [ ! -c "$cap_node" ]; then
                    mknod -m 444 "$cap_node" c "$caps_major" "$minor"
                fi
                if [ -d /dev/char ] && [ ! -e "/dev/char/${caps_major}:${minor}" ]; then
                    ln -sf "../nvidia-caps/nvidia-cap${minor}" "/dev/char/${caps_major}:${minor}"
                fi
            done
        fi
        ;;
    --unbind)
        for dst in /dev/nvidiactl /dev/nvidia-uvm /dev/nvidia-modeset /dev/nvidia[0-9]*; do
            [ -e "$dst" ] || continue
            unbind_one "$dst"
        done
        if [ -d /sys/module/nvidia_uvm ] && ! stock_uvm_loaded; then
            rmmod nvidia_uvm 2>/dev/null || true
        fi
        if [ -d /sys/module/nvidia ] && ! stock_nvidia_loaded; then
            rmmod nvidia 2>/dev/null || true
        fi
        if ! stock_nvidia_loaded && [ -d /dev/nvidia-caps ]; then
            for cap_node in /dev/nvidia-caps/nvidia-cap1 /dev/nvidia-caps/nvidia-cap2 /dev/nvidia-caps/nvidia-cap4323; do
                [ -c "$cap_node" ] && rm -f "$cap_node"
            done
            rmdir /dev/nvidia-caps 2>/dev/null || true
        fi
        ;;
    *)
        echo "Usage: $0 [--bind|--unbind]" >&2
        exit 2
        ;;
esac
