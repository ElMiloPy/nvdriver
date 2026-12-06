# Field report: RTX A4500 Laptop GPU (`GA104GLM`, 16 GB), Debian 13, kernel 7.1.13 — GA104 GSP-RM bring-up, R620 CUDA/UVM/NVML parity, and Vulkan 1.4

Status: **working on live silicon via VFIO QEMU/KVM** (GSP-RM boot/unload, `nvidia-smi` under both `580.178.04` and host `620.70.10` userspace, 6/6 `ga10x_cuda_smoke.py` compute/event/UVM/graph/VMM checks, 3× module-reload CUDA soak, Vulkan 1.4 transfer + compute, and DRM/NVKMS render/buffer/sync primitives verified).
Tested 2026-12-05 on branch `ga104glm-a4500-laptop` based on `e0bcddc` (`e0bcddcdbbac1b720141d84ca9956c824c72523c`). Everything below was directly measured inside disposable VFIO QEMU/KVM VMs (`tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --rombar-off`); evidence categories are tagged `[O]` (observed on live silicon) vs `[A]` (static analysis / header or disassembly derivation).

Host identifiers (hostname, GPU UUID, serial number, local user paths) are redacted.

## Environment

- **GPU:** 1× NVIDIA RTX A4500 Laptop GPU (`GA104GLM`, `10de:24ba`, rev `a1`, subsys `1028:0b2a`), `PMC_BOOT_0 = 0xb74000a1` (`arch 0x17`, `GA104`), 16 GiB GDDR6 (`FB length = 0x400000000`, VMM usable `15557 MiB` on `nvidia_rs` vs `16003 MiB` on stock), compute capability 8.6 (`sm_86`), VBIOS `94.04.7F.40.49`, power limit `90 W` (range `1 W – 125 W`).
- **IOMMU / VFIO setup:** `0000:01:00.0` (VGA) and `0000:01:00.1` (GA104 High Definition Audio, `10de:228b`) sit in an isolated IOMMU group bound to `vfio-pci`; SeaBIOS hangs if VGA option ROM is enabled in passthrough, so `--rombar-off` (`rombar=0`) is required.
- **OS:** Debian 13, kernel `7.1.13+deb13-amd64` (x86_64, `NV_RS_KERNEL_IBT` offline gate enforced).
- **Firmware:** `nvidia/580.178.04/gsp_ga10x.bin` (`0x4783000` bytes `.fwimage`) for default `ga10x_gsp=1`; host also carries `nvidia/620.70.10/gsp_ga10x.bin` (`.fwversion` `"620.70.10"`).
- **Userspace:** Both unmodified host `620.70.10` (`nvidia-smi`, `libnvidia-ml.so.620.70.10`, `libcuda.so.620.70.10`, Vulkan ICD `1.4.357`) and staged `580.178.04` binaries (`nvidia-smi`, `libcuda.so.580.178.04`, `libnvidia-ml.so.580.178.04`, `libnvidia-ptxjitcompiler.so.580.178.04`).
- **Stock baseline:** Stock host `620.70.10` open kernel modules (`nvidia.ko`, `nvidia-uvm.ko`) run inside the same `--driver stock --rombar-off` VFIO harness.

## What worked `[O]`

### 1. GA104GLM GSP-RM boot & clean teardown (`ga10x_gsp=1`, `runtime_engines=1`)

From VFIO guest boot log:

```text
nvidia_rs 0000:01:00.0: streaming DMA mask raised to 47 bits (DMA leases and the coherent mask stay at 32)
nvidia_rs 0000:01:00.0: ga10x: PMC_BOOT_0, GFW boot, WPR2 hi b74000a1 3ff 0 0
nvidia_rs 0000:01:00.0: ga10x: VBIOS: image0, image 0xe0 at, FWSEC desc, ucode id fe00 24600 411ac 9
nvidia_rs 0000:01:00.0: ga10x: gsp_ga10x.bin: .fwimage bytes, pages, runs, signature bytes 4783000 4783 24 1000
nvidia_rs 0000:01:00.0: ga10x: WPR2: start, heap, ELF, FRTS 3f3500000 3f3600000 3fb670000 3ffe00000
nvidia_rs 0000:01:00.0: ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 3ffe000 3ffee00
nvidia_rs 0000:01:00.0: ga10x: booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000
nvidia_rs 0000:01:00.0: ga10x: sequencer: writes, modifies, polls, other 138 0 68 4
nvidia_rs 0000:01:00.0: ga10x: GSP-RM up: ms after booter-load, result 77e 0 0 0
nvidia_rs 0000:01:00.0: ga10x: static info: FB length, heap base, limit, BAR1 root 400000000 4040000 3efbdffff 3f1ca9000
nvidia_rs 0000:01:00.0: ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
nvidia_rs 0000:01:00.0: ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 0 1 3 6
nvidia_rs 0000:01:00.0: ga10x: events: on (rc, GPU, TOP_EN) 0 100 5 0
...
nvidia_rs 0000:01:00.0: ga10x: fwsec-sb: result, status 0 0 0 0
nvidia_rs 0000:01:00.0: ga10x: booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0
```

Every test run completed with `rmmod_ok: true` and `clean_unload: true`, with host kernel taint unchanged (`4160`).

### 2. Side-by-side CUDA & `nvidia-smi` results vs. stock `620.70.10` `[O]`

| Workload / Mode | Stock `620.70.10` | `nvidia_rs` (`580.178.04` userspace) | `nvidia_rs` (`driver_version=620.70.10` + `620.70.10` userspace) |
|---|---|---|---|
| `nvidia-smi` summary | `N/A 55C P0 32W / 90W` | Passes | `N/A 54C P0 31W / 90W` (zero `ERR!`, `sleep 1` after open) |
| `nvidia-smi -q` sensors | Temp + Power Draw `31.26–33.19 W`, Cap `90 W` | Temp + Power Draw `31.21 W`, Cap `90 W` | Temp `55.12 C`, Inst Power Draw `31.21 W`, Cap `90.00 W` (`1–125 W`) |
| `ga10x_cuda_smoke.py` (6/6 checks) | `GA10X_CUDA_SMOKE_PASS` (`0.413 ms` D2D) | `GA10X_CUDA_SMOKE_PASS` (`0.436 ms` D2D) | `GA10X_CUDA_SMOKE_PASS` (`1.258 ms` explicit / `0.438 ms` auto) |
| 3× unload/reload CUDA soak | — | — | 3/3 `GA10X_CUDA_SMOKE_PASS` (`clean_unload: true`) |
| `driver_version=auto` (`nvidia-smi && ga10x_cuda_smoke.py`) | — | — | `GA10X_CUDA_SMOKE_PASS` (`clean_unload: true`) |

All 6 `ga10x_cuda_smoke.py` sub-checks passed:

- `DEVICE`: `NVIDIA RTX A4500 Laptop GPU sm_86 vram_mib=15557`
- `VEC_ADD_D2D_EVENT: OK`
- `ATOMIC_SUM: OK count=16384`
- `PINNED_HOST_ASYNC: OK`
- `UVM_MANAGED: OK count=1024`
- `CUDA_GRAPH: OK count=2048` (exercises `cuMemCreate` / `cuMemMap` / `cuMemSetAccess` VMM paths)

### 3. Vulkan 1.4 & DRM / NVKMS (`driver_version=620.70.10`, `modeset=1`) `[O]`

- **`vulkan_smoke /dev/dri/card0`** (host `620.70.10` ICD, `api=1.4.357`):
  `DRM_OK node=/dev/dri/card0 dev=226:0 driver=nvidia-drm gpu_id=0x100 primary=0 alloc=1 fence_err=0 dmabuf_err=0 cap1_rc=0 cap1=0`
  `VK_DEVICE name="NVIDIA RTX A4500 Laptop GPU" vendor=0x10de device=0x24ba api=1.4.357`
  `VK_TRANSFER_OK dwords=256 pattern=0xdeadbeef`
  `VK_COMPUTE_OK dwords=256 sample0=307 sample255=1072`
  `VK_SMOKE_PASS`
- **`desktop_drm_smoke /dev/dri/card0`**: `14/16` checks passed (`open_drm`, `version`, `client_caps`, `resources`, `dumb_fb`, `dev_info`, `dmabuf_fence_supported`, `gem_nvkms`, `prime_dmabuf`, `gem_usermem`, `semsurf_sync`, `dpy_conn_roundtrip`, `crtc_crc32`, `unique_id` all `true`; `counts: {"crtcs": 4, "connectors": 8, "encoders": 8, "modes": 0}` on the unattached VFIO dGPU).

## Fixes landed for R620 userspace on GA10x (`[A]` + `[O]`)

1. **R620 `NV_CHANNEL_ALLOC_PARAMS` (`0xc56f`) over GSP-RM mirror + PID version fallback (`src/nvidia/kernel/gsp_route.rs`, `src/nvidia/kernel/rmapi_node.rs`, `src/nvidia/src/rmapi/node.rs`)**:
   - Channel allocation passes an `0xa06c` TSG parent mirrored only in `gsp_route`; `gsp_route::has_object` now informs `nv_rs_rmapi_prepare` so it asks for the full `376`-byte R620 struct.
   - `libcuda.so.620.70.10` queries `CMD_BUILD_VERSION` (`0x101`) on a short-lived `/dev/nvidiactl` probe FD, closes it, and opens a fresh long-lived FD without re-running `0x101`/`0xd2`; `ControlNode` now keeps a bounded 64-slot PID fallback table (`userspace_from_r620_for_pid`).
2. **R620 UVM ioctl ABI (`UVM_FREE` `0x22` & `UVM_UNREGISTER_CHANNEL` `0x1c`) (`src/nvidia/src/uvm/ioctl.rs`, `src/nvidia/src/uvm/va_space.rs`, `src/nvidia/kernel/uvm_node.rs`, `kernel-open/nvidia/uvm_node.c`)**:
   - In R620 (`uvm_ioctl.h`), `UVM_FREE_PARAMS` dropped `length` (`0x18` → `0x10`, `rmStatus` `+0x10` → `+0x08`) and `UVM_UNREGISTER_CHANNEL_PARAMS` dropped `gpuUuid` (`0x1c` → `0x0c`, `rmStatus` `+0x18` → `+0x08`). Without this translation, `cuMemSetAccess` failed `UVM_CREATE_EXTERNAL_RANGE` (`0x49`) with `UVM_ADDRESS_IN_USE` (`0x68`) / `CUresult=1` on reused VAs after `UVM_FREE`.
3. **R620→R580 telemetry control translations (`src/nvidia/src/rmapi/r620_translate.rs`, `server.rs`)**:
   - Added verified layouts for `0x2080_852e` (528 ↔ 1,432 B), `0x2080_852f` (776 ↔ 844 B), `0x2080_853a` (1,456 ↔ 17,392 B), `0x2080_853b` (1,832 ↔ 76,540 B), `0x2080_a612` (11,680 ↔ 54,352 B), `0x2080_a613` (16,916 ↔ 79,936 B), and `0x2080_a618` (8,620 ↔ 20,512 B), eliminating all `ERR!` fields in `nvidia-smi`.
4. **VFIO runner `.ko.{xz,zst,gz}` support & `620.70.10` firmware enum (`tools/vm/run_vfio_guest.py`, `src/nvidia/src/gpu/gsp_image.rs`, `gsp_ucode.rs`)**:
   - Added compressed host `.ko.{xz,zst,gz}` staging for `--driver stock` on modern Debian/Arch/Fedora kernels and registered `GspFwRelease::V620_70_10` (`"620.70.10"`).

## Open items / Remaining gaps `[O]`

1. **`t=0` first-sample power reading (`751W`) & `nvidia-smi -q` `Average Power Draw: N/A` (`0x2080_a613`)**:
   Immediately upon first open (before GSP-RM completes a ~1 s PMU sampling window), the first `0x2080_a613` call from R580 GSP-RM returns `totalGpuPowermW = 751573` (`0xb77d5` mW = `751W`), settling to `31W` (`31213–31260 mW`) 1 s later. Additionally, `Average Power Draw` and `Requested Power Limit` print `N/A` / `Invalid Argument` in `nvidia-smi -q`.
2. **Cold-start CUDA under `driver_version=auto` without prior `nvidia-smi`**:
   On a freshly loaded `nvidia_rs.ko driver_version=auto`, running `ga10x_cuda_smoke.py` before any `0xd2` (`NV_ESC_CHECK_VERSION_STR`) caller fails `cuInit` with `CUresult=803` because `libcuda.so.620.70.10` queries `CMD_BUILD_VERSION` (`0x101`) first while the initial auto store serves the default `620.73.04` (`gsp_abi=620`). Passing `driver_version=620.70.10` or running `nvidia-smi` first works cleanly.
3. **Alternate `ga10x_gsp=0` + `gsp_abi=620` path**:
   Probing `ga10x_gsp=0 gsp_abi=620 driver_version=620.70.10` missed `nvidia/620.70.06/gsp_ga10x.bin` (`-2`) and `nvidia/ga102/gsp/booter_load-580.bin` (`-2`) and failed `cuInit` with `CUresult=100` (with `CleanUnload` still succeeding).
4. **Desktop scanout in VFIO (`modes=0`)**:
   In the headless VFIO guest with no physical panel or external display attached to the dGPU (laptop panel is muxed to `i915` on the host), `desktop_drm_smoke` reports `counts.modes = 0` (`connector: false`, `modeset_ioctl: false`). Render-node Vulkan 1.4 still passed cleanly via `/dev/dri/card0`.
