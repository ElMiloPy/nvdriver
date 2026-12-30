# Field report: Dual GeForce GTX 1080 Mobile (GP104M, 2× 8 GiB), bare-metal Debian 13 kernel 7.3.4: pre-GSP EVO 4K60 Wayland, CUDA, 3D & video

Status: **observed on physical silicon, 2026-12-30**, on development branch `gp104m-gtx1080-mobile` rebased onto `upstream/master` `44f3b87d` (hardware benchmark captured at `99a74ef0`), compared head-to-head against the proprietary NVIDIA `580.196.11` driver on the same bare-metal laptop.

`[O]` = observed on this hardware, `[A]` = derived from source or arithmetic, not measured.

Redacted: hostnames, user names, LAN addresses, local paths, GPU UUIDs, filesystem UUIDs, and serial numbers.

### GPU, PCI ID & VRAM
- 2× NVIDIA GeForce GTX 1080 Mobile (`GP104M`, `10de:1be0`), 8 GiB GDDR5X each.
- Laptop: ASUS ROG GX800VHK (SLI-class dual discrete GPU chassis).
  - GPU 0: connected to an external 4K 60 Hz display over `HDMI-A-1` (256-byte EDID, `3840×2160@60Hz`).
  - GPU 1: headless secondary discrete GPU.
- The internal 18.4" 4K eDP panel was hardware-faulty prior to testing and could not be evaluated.

### Distro, kernel, stock userspace & nvdriver commit
- OS: Debian 13, kernel `7.3.4+deb13-amd64`.
- nvdriver: branch `gp104m-gtx1080-mobile` rebased on `upstream/master` **`44f3b87d`** (bare-metal test run at `99a74ef0`).
- Proprietary baseline & userspace: NVIDIA **`580.196.11`**.
- Kernel modules: standalone `nvidia_rs.ko`, `nvidia_rs_modeset.ko`, `nvidia_rs_drm.ko`, and `nvidia_rs_peermem.ko`.

### Milestones reached `[O]`
- [x] Both GPUs bind cleanly with `nvidia_rs`, zero oops, zero D-state hangs, zero Xids.
- [x] Standalone EVO (`0x987d` / `0x927c`) `nvidia_rs_modeset` + `nvidia_rs_drm` drives `gdm` / GNOME Wayland at `3840×2160@60Hz` on `HDMI-A-1`.
- [x] CUDA Driver API compute, transfers, and kernel launches pass on both GPU 0 and GPU 1.
- [x] OpenGL ES 3.2, Vulkan, and H.264 NVDEC/NVENC run alongside the live Wayland desktop.
- [x] Paired head-to-head CUDA benchmark collected against proprietary `580.196.11` on the same machine.

### What works `[O]`
- **Desktop & Display:** `gdm` starts cleanly in Wayland mode on `HDMI-A-1` (`3840×2160@60Hz`) using the 256-byte EDID path (`drm_edid_alloc`) with zero `PGRAPH`/`PFIFO`/`semsurf`/Xid errors.
- **3D & Video:** OpenGL ES 3.2, Vulkan, and NVDEC/NVENC H.264 pass on both GPU 0 and GPU 1 alongside the active desktop session.
- **Compute:** CUDA Driver API kernels, pinned H2D/D2H transfers, VRAM D2D/memset, and launch-latency probes succeed on both GPUs.
- **Stability:** Kernel taint remained at expected out-of-tree bits (`12288`), no `D`-state processes (`nv_open_q`/`nvidia`), and clean return to `gdm` active on `nvidia_rs` after stock baseline testing.

### Paired head-to-head benchmark vs. proprietary `580.196.11` `[O]`

Measured on the same bare-metal hardware with an identical self-contained CUDA Driver API benchmark (`sm_61` PTX, 256 MiB transfers, 2,000 empty kernel launches, `640×256×10000×8` FP32 FMA kernel).

| Metric | Proprietary `580.196.11` | `nvidia_rs` (`99a74ef0`) | Ratio / Note |
|---|---:|---:|---|
| **Idle Clocks (`gr / mem`)** — GPU 0 / GPU 1 | `202/405` · `215/405 MHz` (P8) | `607/405` · `607/405 MHz` (P8) | `nvidia_rs` stays at P8 boot clocks |
| **Idle Power / Temp** — GPU 0 / GPU 1 | `11.50 / 10.55 W` · `55 / 55 °C` | `[N/A]` W · `55 / 54 °C` | `220.00 W` limit reported |
| **Cold CUDA Init** — GPU 0 (3 runs, median) | `110.98 / 144.03 / 119.65 ms` (**`119.65 ms`**) | `229.58 / 199.16 / 197.86 ms` (**`199.16 ms`**) | `1.66×` |
| **Visible CUDA VRAM** — GPU 0 / GPU 1 | `8,073 / 8,107 MiB` | `7,680 / 7,680 MiB` | `95.1% / 94.7%` |
| **Kernel Launch Latency (`submit / sync`)** — GPU 0 | `1.66 / 1.66 µs` | **`1.69 / 2.39 µs`** | **`98.2%` submit parity** |
| **Kernel Launch Latency (`submit / sync`)** — GPU 1 | `1.66 / 1.67 µs` | **`1.72 / 2.38 µs`** | **`96.5%` submit parity** |
| **Pinned H2D / D2H** (256 MiB) — GPU 0 | `6.48 / 6.59 GB/s` | `1.65 / 1.67 GB/s` | P8 PCIe Gen 1 link speed |
| **Pinned H2D / D2H** (256 MiB) — GPU 1 | `6.42 / 6.59 GB/s` | `1.64 / 1.67 GB/s` | P8 PCIe Gen 1 link speed |
| **VRAM D2D / Memset** (256 MiB) — GPU 0 | `117.98 / 245.08 GB/s` | `9.45 / 19.08 GB/s` | P8 `405 MHz` GDDR5X |
| **VRAM D2D / Memset** (256 MiB) — GPU 1 | `118.99 / 259.63 GB/s` | `11.00 / 23.18 GB/s` | P8 `405 MHz` GDDR5X |
| **FP32 FMA (`sm_61` PTX)** — GPU 0 | `8.64 TFLOPS` | `2.81 TFLOPS` | P8 `607 MHz` core (`32.5%` of P0) |
| **FP32 FMA (`sm_61` PTX)** — GPU 1 | `8.66 TFLOPS` | `2.80 TFLOPS` | P8 `607 MHz` core (`32.3%` of P0) |

`[A]` Host submission overhead (`1.69 µs` vs. `1.66 µs`) is already at parity with the proprietary driver. The throughput gap on PCIe, GDDR5X, and FP32 is caused by `nvidia_rs` remaining at P8 boot clocks (`607 MHz` core / `405 MHz` memory, PCIe Gen 1) under load rather than boosting to P0.

### Rough edges & stock divergences
- **No P0 boost yet on GP104M `[O]`:** Core/memory clocks and PCIe link speed stay at P8 boot settings (`607/405 MHz`, PCIe Gen 1) during compute workloads.
- **`power.draw` telemetry `[O]`:** Reports `[N/A]` on both GPUs (`220.00 W` power limit is reported correctly).
- **EVO hardware cursor plane (`SD-4962`) `[O]/[A]`:** `nvidia_rs_drm` omits the cursor plane on EVO (`0x987d`) until Core cursor methods are implemented, so Wayland compositors cleanly composite the cursor onto the primary plane instead of displaying an invisible cursor.
- **Internal eDP panel `[O]`:** Hardware-faulty prior to testing (external TCON fault); display testing covers `HDMI-A-1` only.

### Verification & hygiene
- `python3 tools/check_rust_hygiene.py --diff-base upstream/master`: PASS (0 findings).
- `cargo fmt --all -- --check`: PASS.
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS.
- `cargo test --workspace`: 5,665 / 5,665 PASS.
- `make modules` + `tools/check_kernel_module.py` (Debian 13 `7.3.4+deb13-amd64`): PASS (`largest_stack: 1024`, `ibt_gate_enforced: true`, 0 `memcpy`/`memset`/`memmove`, 0 GOT relocations, 0 SIMD/unwind).
- Modeset offline tests (`test_modeset_{core_notifier_bind,display_session,offscreen_export,vblank_sem}.py`): 6/6 OK after scoping tiled `NO_SCANOUT` VRAM allocation to EVO (`0x927c`).
