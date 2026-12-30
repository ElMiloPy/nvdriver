# Field report: Dual GeForce GTX 1080 Mobile (GP104M, 2× 8 GiB), bare-metal Debian 13 kernel 7.3.4: pre-GSP EVO 4K60 Wayland, CUDA, 3D & video

Status: **observed on physical silicon, 2026-12-30**, on development branch `gp104m-gtx1080-mobile` rebased onto `upstream/master` `665d159f` (hardware benchmark captured at `fa83adbb`), compared head-to-head against the proprietary NVIDIA `580.196.11` driver on the same bare-metal laptop.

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
- nvdriver: branch `gp104m-gtx1080-mobile` rebased on `upstream/master` **`665d159f`** (bare-metal test run at `fa83adbb`).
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

| Metric | Proprietary `580.196.11` | `nvidia_rs` (`99a74ef0` baseline) | `nvidia_rs` (`fa83adbb`) | Note |
|---|---:|---:|---:|---|
| **Clocks (`gr / mem`)** — GPU 0 / GPU 1 | `202/405` · `215/405 MHz` (idle P8) | `607/405` · `607/405 MHz` (P8) | **`1468/405` · `1468/405 MHz` (P0)** | Safe boot-voltage NAFLL P0 (`SD-4963`) |
| **PCIe Link Gen** — GPU 0 / GPU 1 | `Gen 3` (`x8`) | `Gen 1` (`x8`) | **`Gen 3` (`3/3`)** | Pascal XP Gen 3 retrain (`0x8c040`) |
| **Idle Power / Temp** — GPU 0 / GPU 1 | `11.50 / 10.55 W` · `55 / 55 °C` | `[N/A]` W · `55 / 54 °C` | `[N/A]` W · `55 / 56 °C` | `220.00 W` limit; firmware-locked WPR1 (`0x14`) |
| **Cold CUDA Init** — GPU 0 (3 runs, median) | `110.98 / 144.03 / 119.65 ms` (**`119.65 ms`**) | `229.58 / 199.16 / 197.86 ms` (**`199.16 ms`**) | `160.68 / 134.75 / 133.34 ms` (**`134.75 ms`**) | `1.13×` (`-32%` vs. baseline) |
| **Cold CUDA Init** — GPU 1 (3 runs, median) | — | — | `134.00 / 134.08 / 134.05 ms` (**`134.05 ms`**) | Consistent headless init |
| **Visible CUDA VRAM** — GPU 0 / GPU 1 | `8,073 / 8,107 MiB` | `7,680 / 7,680 MiB` | **`8,107 / 8,107 MiB`** | `100%` headless match (`0x0550_0000` reserve) |
| **Kernel Launch Latency (`submit / sync`)** — GPU 0 | `1.66 / 1.66 µs` | `1.69 / 2.39 µs` | **`1.64 / 1.64 µs`** (med `1.68 / 1.68 µs`) | **`~100%` submit & sync parity** |
| **Kernel Launch Latency (`submit / sync`)** — GPU 1 | `1.66 / 1.67 µs` | `1.72 / 2.38 µs` | **`1.65 / 1.65 µs`** (med `1.66 / 1.67 µs`) | **`~100%` submit & sync parity** |
| **Pinned H2D / D2H** (256 MiB) — GPU 0 | `6.48 / 6.59 GB/s` | `1.65 / 1.67 GB/s` | **`6.47 / 6.58 GB/s`** | **`99.8%` parity** (`3.92×` vs. baseline) |
| **Pinned H2D / D2H** (256 MiB) — GPU 1 | `6.42 / 6.59 GB/s` | `1.64 / 1.67 GB/s` | **`6.42 / 6.58 GB/s`** | **`99.9%` parity** (`3.91×` vs. baseline) |
| **VRAM D2D / Memset** (256 MiB) — GPU 0 | `117.98 / 245.08 GB/s` | `9.45 / 19.08 GB/s` | `9.43 / 18.94 GB/s` | Remaining gap: `405 MHz` GDDR5X MCLK |
| **VRAM D2D / Memset** (256 MiB) — GPU 1 | `118.99 / 259.63 GB/s` | `11.00 / 23.18 GB/s` | `10.97 / 23.18 GB/s` | Remaining gap: `405 MHz` GDDR5X MCLK |
| **FP32 FMA (`sm_61` PTX)** — GPU 0 | `8.64 TFLOPS` | `2.81 TFLOPS` | **`6.80–6.84 TFLOPS`** (med `6.80`) | **`78.7%` of stock** (`2.42×` vs. baseline) |
| **FP32 FMA (`sm_61` PTX)** — GPU 1 | `8.66 TFLOPS` | `2.80 TFLOPS` | **`6.78–6.82 TFLOPS`** (med `6.80`) | **`78.5%` of stock** (`2.43×` vs. baseline) |

`[A]` Host submission latency (`1.64–1.69 µs`), visible VRAM (`8,107 MiB`), and PCIe Gen 3 H2D/D2H throughput (`6.47 / 6.58 GB/s` vs. `6.48 / 6.59 GB/s`) are now at parity with the proprietary `580.196.11` driver. Open-loop NAFLL P0 boost (`SD-4963`) lifts FP32 compute from `2.81` to `6.80–6.84 TFLOPS` (`1468 MHz` at boot voltage). The remaining gaps are GDDR5X MCLK (`405 MHz` vs. `5005 MHz`), Pascal Voltage 3.x PWM scale decoding (for >`1468 MHz` up to `1771 MHz`), and `power.draw` telemetry (firmware-locked WPR1).

### Rough edges & stock divergences
- **Open-loop P0 core boost capped at boot voltage (`SD-4963`) `[O]`:** `gp104_p0_boost` safely steps `XBAR`/`SYS`/`GPC` NAFLL domains to `1417/1417/1468 MHz` with a `78/84 °C` host thermal guard. `read_prom_vbios_volt_pwm_3x_logic` now decodes the Voltage 3.x `LOGIC` PWM scale (`base = 300 mV`, `scale = +1,000 mV`), exposing exact live rail readings in `hwmon` (`706 mV` GPU 0, `693 mV` GPU 1 at boot duties `0x41`/`0x3f` of period `0xa0`). Writing `VID0_PWM_1` does not raise the rail above `1.00 V` on this board (PRIV-locked), so the driver safely stays at the boot-voltage `1468 MHz` target (`6.80–6.84 TFLOPS`).
- **GDDR5X MCLK stays at `405 MHz` `[O]`:** Upstream `gp104_mclk.rs` / `gp104_mclk_latch.rs` cover Tesla P4 GDDR5 (`3003 MHz`) offline and are not yet wired for GP104M GDDR5X (`5005 MHz`) with EVO vblank synchronization on `HDMI-A-1`.
- **`power.draw` telemetry `[O]`:** Reports `[N/A]` on both GPUs (`220.00 W` power limit is reported). Fixing nested PCIR container auditing in `rom_prom.rs` (`PCIR.blocks = 0x0148 > NPDE.next_blocks = 0x0079`) resolved `gp104_pmu_i2c` stage `0x12`, advancing both GPUs to stage `0x14` (`ExistingWpr::ForeignLocked`, `-EBUSY`), where the driver safely declines to tear down a pre-existing firmware-locked WPR1 region.
- **EVO hardware cursor plane (`SD-4962`) `[O]/[A]`:** `nvidia_rs_drm` omits the cursor plane on EVO (`0x987d`) until Core cursor methods are implemented, so Wayland compositors cleanly composite the cursor onto the primary plane instead of displaying an invisible cursor.
- **Internal eDP panel `[O]`:** Hardware-faulty prior to testing (external TCON fault); display testing covers `HDMI-A-1` only.

### Verification & hygiene
- `vbios_volt_devices` unit tests: 2/2 PASS (including positive & negative `read_prom_vbios_volt_pwm_3x_logic`).
- `rom_prom` unit tests: 10/10 PASS (including nested PCIR container positive & overflow-rejection tests).
- `gp104_p0_boost` unit tests: 4/4 PASS.
- `mmu::vram` unit tests: 25/25 PASS.
- `check_rust_hygiene.py --diff-base upstream/master`: PASS (`HYGIENE_OK`).
- `make modules` + `tools/check_kernel_module.py` (Debian 13 `7.3.4+deb13-amd64`): PASS (`largest_stack: 1016`, `ibt_gate_enforced: true`, 0 `memcpy`/`memset`/`memmove`, 0 GOT relocations, 0 SIMD/unwind).
- Modeset offline tests (`test_modeset_{core_notifier_bind,display_session,offscreen_export,vblank_sem}.py`): 6/6 OK after scoping tiled `NO_SCANOUT` VRAM allocation to EVO (`0x927c`).
