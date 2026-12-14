# Field report: RTX A4500 Laptop GPU (`GA104GLM`, 16 GB), Debian 13, kernel 7.1.13 — GA104 GSP-RM bring-up, 77/77 R620 CUDA/NVENC/NVDEC parity, and Vulkan 1.4 / OpenGL 4.6

Status: **working on live silicon via VFIO QEMU/KVM** (GSP-RM boot/unload, `nvidia-smi` under both `580.178.04` and host `620.70.10` userspace, 6/6 `ga10x_cuda_smoke.py` + 3× module-reload soak, **77/77 `cuda_parity_suite` 0-diff** with CUDA 13.5 libraries, **NVENC & NVDEC H.264/HEVC 0-diff** bitstream & YUV parity, **R620 `modeset_bridge` (`MODESET_BRIDGE_ABI=620`) + stock `620.70.10` `nvidia-modeset.ko`/`nvidia-drm.ko` 0-diff** on **Vulkan 1.4 3D/sparse** and **OpenGL 4.6 / EGL 1.5 FBO**, plus standalone `nvidia_rs_modeset.ko`/`nvidia_rs_drm.ko` DRM/Vulkan 1.4 3D/sparse).
Tested 2026-12-05 on branch `ga104glm-a4500-laptop` based on `e0bcddc` (`e0bcddcdbbac1b720141d84ca9956c824c72523c`). Everything below was directly measured inside disposable VFIO QEMU/KVM VMs (`tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --rombar-off`); evidence categories are tagged `[O]` (observed on live silicon) vs `[A]` (static analysis / header or disassembly derivation).

Host identifiers (hostname, GPU UUID, serial number, local user paths) are redacted.

## Environment

- **GPU:** 1× NVIDIA RTX A4500 Laptop GPU (`GA104GLM`, `10de:24ba`, rev `a1`, subsys `1028:0b2a`), `PMC_BOOT_0 = 0xb74000a1` (`arch 0x17`, `GA104`), 16 GiB GDDR6 (`FB length = 0x400000000`, VMM usable `15557 MiB` on `nvidia_rs` vs `16003 MiB` on stock), compute capability 8.6 (`sm_86`), VBIOS `94.04.7F.40.49`, power limit `90 W` (range `1 W – 125 W`).
- **IOMMU / VFIO setup:** `0000:01:00.0` (VGA) and `0000:01:00.1` (GA104 High Definition Audio, `10de:228b`) sit in an isolated IOMMU group bound to `vfio-pci`; SeaBIOS hangs if VGA option ROM is enabled in passthrough, so `--rombar-off` (`rombar=0`) is required.
- **OS:** Debian 13, kernel `7.1.13+deb13-amd64` (x86_64, `NV_RS_KERNEL_IBT` offline gate enforced).
- **Firmware:** `nvidia/580.178.04/gsp_ga10x.bin` (`0x4783000` bytes `.fwimage`) for default `ga10x_gsp=1`; host also carries `nvidia/620.70.10/gsp_ga10x.bin` (`.fwversion` `"620.70.10"`).
- **Userspace:** Both unmodified host `620.70.10` (`nvidia-smi`, `libnvidia-ml.so.620.70.10`, `libcuda.so.620.70.10`, `libnvidia-encode.so.1`, `libnvcuvid.so.1`, CUDA 13.5 math/NVRTC libraries, Vulkan ICD `1.4.357`, OpenGL `4.6.0` / EGL `1.5`) and staged `580.178.04` binaries (`nvidia-smi`, `libcuda.so.580.178.04`, `libnvidia-ml.so.580.178.04`, `libnvidia-ptxjitcompiler.so.580.178.04`).
- **Stock baseline:** Stock host `620.70.10` open kernel modules (`nvidia.ko`, `nvidia-uvm.ko`, `nvidia-modeset.ko`, `nvidia-drm.ko`) run inside the same `--driver stock --rombar-off` VFIO harness.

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
| `nvidia-smi -q` sensors | Temp + Power Draw `31.26–33.19 W`, Avg `31.50 W`, Cap `90 W` | Temp + Power Draw `31.21 W`, Cap `90 W` | Temp `55.12 C`, Avg `29.88 W` (t=0) / `30.48–31.01 W`, Inst `29.88–31.08 W`, Cap/Req `90.00 W` (`1–125 W`) |
| `ga10x_cuda_smoke.py` (6/6 checks) | `GA10X_CUDA_SMOKE_PASS` (`0.413 ms` D2D) | `GA10X_CUDA_SMOKE_PASS` (`0.436 ms` D2D) | `GA10X_CUDA_SMOKE_PASS` (`1.258 ms` explicit / `0.438 ms` auto) |
| 3× unload/reload CUDA soak | — | — | 3/3 `GA10X_CUDA_SMOKE_PASS` (`clean_unload: true`) |
| `driver_version=auto` (`nvidia-smi` or R620 `modeset_bridge` cold start) | — | — | **Full stack PASS** (77/77 CUDA + NVENC/NVDEC + Vulkan + GL + `nvidia-smi -q -d POWER`, `clean_unload: true`) |
| **77/77 CUDA Parity Suite (`cuda_parity_suite`, `sm_86`, CUDA 13.5)** | `passed: true` (`7889.4 ms`), `clean_unload: true` | — | **0-diff** (`passed: true`, `6835.9 ms`, `clean_unload: true`) |
| **NVENC + NVDEC H.264 (`cuda_nvdec_nvenc_bitstream_parity`)** | `7810` B (`2ac2fa856679b2ed`) / YUV `393216` B (`9d852bb7ffbe0c43`) | — | **0-diff** (`2ac2fa856679b2ed` / `9d852bb7ffbe0c43`, `clean_unload: true`) |
| **NVENC + NVDEC HEVC (`cuda_nvdec_nvenc_bitstream_parity --hevc`)** | `16484` B (`65f5c04290f33638`) / YUV `393216` B (`5a19092fbb2ab150`) | — | **0-diff** (`65f5c04290f33638` / `5a19092fbb2ab150`, `clean_unload: true`) |

All 6 `ga10x_cuda_smoke.py` sub-checks passed:

- `DEVICE`: `NVIDIA RTX A4500 Laptop GPU sm_86 vram_mib=15557`
- `VEC_ADD_D2D_EVENT: OK`
- `ATOMIC_SUM: OK count=16384`
- `PINNED_HOST_ASYNC: OK`
- `UVM_MANAGED: OK count=1024`
- `CUDA_GRAPH: OK count=2048` (exercises `cuMemCreate` / `cuMemMap` / `cuMemSetAccess` VMM paths)

And all **77/77 `cuda_parity_suite` checks** matched stock `620.70.10` with **0-diff** across compute/math/memory digests (memset, H2D/D2H, D2D 16 MiB, zero-copy, 2D/pitch async, WMMA/shfl `2719744`, cuBLAS `0x9ae69dc5`/`0xea699dc5`/`0xebb69dc5`, cuBLASLt `0x4a699dc5`, cuFFT 1D/2D `0xa040fd07`/`0x172a25d6`, cuRAND `0x3322e91b`, cuSPARSE `0xb8b96ac5`, cuSOLVER `0x1f2ae445`, NVRTC `0x33558dc5`, UVM managed `0x5050221f`, global/tex2d/surf3d, VMM/async pool/graphs/capture `0x3c903805`, FP64 3D `0xd2c288f6f678df96`, multi-stream `0x18c9d885`, multi-ctx `0x033caa97`, IPC events & MP). Only metadata attribute diffs remain: `pageable_memory_access` (`0` vs `1` stock) and `total_mem` (`16313483264` vs `16781344768` stock).

### 3. Vulkan 1.4, OpenGL 4.6 / EGL 1.5 & DRM / NVKMS (`driver_version=620.70.10`, `modeset=1`) `[O]`

- **R620 `modeset_bridge` (`MODESET_BRIDGE_ABI=620`) + stock `620.70.10` `nvidia-modeset.ko` + `nvidia-drm.ko modeset=1`**:
  - Cleanly initialized `card0` and `renderD128` with zero `nvidia-modeset` / `nvidia-drm` errors (`0xc370_0901` and `0x0073_1369` `status=0x0`, `clean_unload: true`).
  - **`vulkan_smoke /dev/dri/card0`** (host `620.70.10` ICD, `api=1.4.357`): `DRM_OK` / `VK_TRANSFER_OK` / `VK_COMPUTE_OK` / `VK_SMOKE_PASS`.
  - **`vk_3d_sparse_smoke`** (256×256 Vulkan graphics pipeline render + 2 MiB `SPARSE_BINDING` buffer bind & readback): **0-diff vs stock `620.70.10`** (`render_digest: 0xa7378ee4141831eb`, `sparse_digest: 0x9f5d65c8bba22325`, `corner_rgba: 0x0d1440ff`, `center_rgba: 0x434576ff`, `sparse_binding=1`, `sparse_residency_buffer=1`, `clean_unload: true`).
  - **`egl_gl_smoke`** (`EGL 1.5` NVIDIA device via `EGL_KHR_no_config_context` + `OpenGL 4.6.0 NVIDIA 620.70.10` FBO triangle render): **0-diff vs stock `620.70.10`** (`fbo_digest: 0x10636f2a796a3f43`, `corner_rgba: [13,13,25,255]`, `center_rgba: [67,69,118,255]`, `gl_err: 0`, `clean_unload: true`).
- **Standalone `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko modeset=1`**:
  - **`vulkan_smoke /dev/dri/card0`**: `VK_SMOKE_PASS`.
  - **`vk_3d_sparse_smoke`**: **0-diff vs stock `620.70.10`** (`render_digest: 0xa7378ee4141831eb`, `sparse_digest: 0x9f5d65c8bba22325`), `clean_unload: true`.
  - **`desktop_drm_smoke /dev/dri/card0`**: `14/16` checks passed (`open_drm`, `version`, `client_caps`, `resources`, `dumb_fb`, `dev_info`, `dmabuf_fence_supported`, `gem_nvkms`, `prime_dmabuf`, `gem_usermem`, `semsurf_sync`, `dpy_conn_roundtrip`, `crtc_crc32`, `unique_id` all `true`; `counts: {"crtcs": 4, "connectors": 8, "encoders": 8, "modes": 0}` on the unattached VFIO dGPU).
  - **`egl_gl_smoke` (honest `[O]` limitation on 580-ABI standalone `nvidia_rs_modeset.ko` vs 620 userspace)**: returns `fbo_incomplete` (`fb_status=36061` = `GL_FRAMEBUFFER_UNSUPPORTED`) with zero RM failures (`clean_unload: true`). Full OpenGL 4.6 parity on 620 userspace uses R620 `modeset_bridge` above.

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
5. **Opt-in R620 `modeset_bridge` ABI (`MODESET_BRIDGE_ABI=620`) & display control/event parity (`kernel-open/modeset_bridge/*`, `src/nvidia/src/gpu/display.rs`, `src/nvidia/kernel/{modeset_ffi.rs,gsp_route.rs,rmapi_node.rs}`, `src/nvidia/src/rmapi/r620_translate.rs`)**:
   - Added `NvGpuInfo.is_soc_disp` (replacing implicit padding at byte 13 while keeping 24 B / 580 layout unchanged), `nv_rs_modeset_get_rm_ops_r620` + `ControlNode::set_negotiated_version`, and `MODESET_BRIDGE_ABI` (`580` default preserved, `620` adds R620 `nvidia_modeset_rm_ops_t` `open_gpu`/`close_gpu(..., reset_aware)` + `is_soc_disp` zeroing).
   - Fixed `NV_RM_KERNEL_OP_ALLOC` trace status dword index (`p[6]` → `p[10]` at `+0x28`), added `0x0073_1369` (`CMD_DISP_DP_GET_CAPS`, 60 B ↔ 64 B, `DSC` @ `+32` → `+36`) translation, and implemented host-side `0xc370_0901` (`NVC370_CTRL_CMD_EVENT_SET_NOTIFICATION`) display event arming in `gsp_route.rs`.
6. **CUDA 13 library fallbacks in parity suite (`tools/cuda_parity_suite.c`)**:
   - Added `.so.13`/`.so.12` `dlopen` fallbacks for cuBLAS, cuBLASLt, cuFFT, NVRTC, and cuSOLVER so `cuda_parity_suite` runs unmodified on CUDA 13.5 toolkits.
7. **GSP-RM `CONTINUATION_RECORD` (`71`), `0x0073_0282` (`HDCP_CTRL`), `0x2080_a61a` (`PWR_POLICY_GET_CONTROL`), and `driver_version=auto` bridge adoption (`src/nvidia/kernel/{ga10x.rs,ga10x_gsp.rs,rmapi_node.rs}`, `src/nvidia/src/gpu/ga10x_gsp.rs`, `src/nvidia/src/rmapi/{client.rs,r620_translate.rs,server.rs}`)**:
   - Implemented multi-packet GSP-RM `CONTINUATION_RECORD` (`0x47`) fragmentation/reassembly in `rpc_inplace_staged` and raised `SCRATCH_BYTES` to `256` KiB, unblocking large telemetry RPCs such as `0x2080_a637` (`96,024` B) so `nvidia-smi -q -d POWER` reports `Average Power Draw` (`29.88 W` at `t=0`, `30.48–31.01 W` thereafter) without a `751 W` spike or `-E2BIG` failure.
   - Added R620↔R580 translations for `0x0073_0282` (`HDCP_CTRL`, `2,600` B ↔ `2,608` B) and `0x2080_a61a` (`PWR_POLICY_GET_CONTROL`, `4,432` B ↔ `13,876` B, restoring `Requested Power Limit: 90.00 W`).
   - Updated `set_modeset_negotiated_version` → `VersionStore::adopt_auto_version` so completing `nv_rs_modeset_get_rm_ops_r620` while `driver_version=auto` (`strict_version_check=0`) publishes the `620.x` bridge string globally; cold-start CUDA (`cuda_parity_suite` 77/77), NVENC/NVDEC, Vulkan 3D/sparse, OpenGL/EGL, and `nvidia-smi` all pass without setting `driver_version=` or priming with `nvidia-smi`.

## Open items / Remaining gaps `[O]`

1. **`t=0` first-sample power reading (`driver_version=580.178.04` 580 `nvidia-smi`)**:
   Under 620.70.10 userspace, `0x2080_a637` (over `CONTINUATION_RECORD`) and `0x2080_a61a` now yield `Average Power Draw: 29.88 W` / `Instantaneous Power Draw: 29.88 W` even at `t=0` and `Requested Power Limit: 90.00 W`. In earlier 580.178.04 userspace testing (prior to `CONTINUATION_RECORD` support, when power read from first-sample `0x2080_a613` before the ~1 s PMU window settled), `t=0` briefly reported `751.57 W` before settling at `t=1 s`; `0x00de_0001` (`RM_USER_SHARED_DATA_REQUEST_DATA_POLL`) returns `0x56` cleanly on both `580` and `620` with no impact on `nvidia-smi`.
2. **Headless compute-only cold-start CUDA under `driver_version=auto` (without `modeset_bridge` or prior `nvidia-smi`)**:
   When neither `nvidia_rs_modeset_bridge.ko` (`MODESET_BRIDGE_ABI=620`) nor `nvidia-smi` has run yet on a freshly loaded `driver_version=auto` module, `libcuda.so.620.70.10` issues `0x101` (`CMD_BUILD_VERSION`) twice with zero `0xd2` calls before returning `CUresult=803` against the default `620.73.04` store (even though `nv-kernel-rmapi-ops.h` `NVOS*` struct sizes/offsets match). With R620 `modeset_bridge` loaded (normal desktop/graphics stack), `driver_version=620.70.10`, or a prior `nvidia-smi` call, cold-start CUDA works cleanly.
3. **Alternate `ga10x_gsp=0` + `gsp_abi=620` path**:
   Probing `ga10x_gsp=0 gsp_abi=620 driver_version=620.70.10` missed `nvidia/620.70.06/gsp_ga10x.bin` (`-2`) and `nvidia/ga102/gsp/booter_load-580.bin` (`-2`) and failed `cuInit` with `CUresult=100` (with `CleanUnload` still succeeding).
4. **Desktop scanout in VFIO (`modes=0`) & standalone EGL FBO**:
   In the headless VFIO guest with no physical panel or external display attached to the dGPU (laptop panel is muxed to `i915` on the host), `desktop_drm_smoke` reports `counts.modes = 0` (`connector: false`, `modeset_ioctl: false`) while `nvidia-modeset`/`nvidia-drm` load and initialize render nodes cleanly with zero HDCP (`0x0073_0282`) or DP/display event (`0x0073_1369`, `0xc370_0901`) errors. Standalone `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko` passes Vulkan 1.4 3D/sparse (`0xa7378ee4141831eb`/`0x9f5d65c8bba22325`) while `egl_gl_smoke` returns `fbo_incomplete` (`fb_status=36061` = `GL_FRAMEBUFFER_UNSUPPORTED`); R620 `modeset_bridge` achieves 0-diff parity on both Vulkan 1.4 3D/sparse and OpenGL 4.6 / EGL 1.5.
