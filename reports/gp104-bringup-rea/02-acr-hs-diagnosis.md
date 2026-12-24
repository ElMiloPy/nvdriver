# GP104 first-open: SEC2 ACR HS diagnosis (beastop VFIO guest, trial admission)

Diagnostic build on the beastop copy only (trial admission patch + stage
notes in `adapter_start.rs::run_legacy_acr_hs_falcon`); worktree untouched.
Beastop source reverted to clean master afterwards. Log:
`manual-vfio-both-20261224-030200.log`.

## Observed `[T]` (guest dmesg bringup notes, BDF `0000:03:00.0`)

- `4c470003 00087000` — ACR plan resolved: SEC2 falcon base `0x87000`.
- `4c470025 00244300` — HS image unpacked: image `0x4300` (17152) bytes,
  header `0x24` (36) bytes, matching `gp10x.fw` records for bundle
  `0x1143150` tags `0x23` / `0x18`. Signature patch location `0x3a20`
  (tag `0x3b`) is inside the image.
- `4c470026 00000012` — after the kick (`CPUCTL=0x2`, Falcon start bit),
  final `CPUCTL=0x12`: HALTED (bit 4) set. The HS halted promptly.
- `4c470006 00000000` — mailbox0 (`falcon_base + 0x040`) reads 0.
- `4c470004 00180000` — FECS size discovery returned invalid; the
  `0x180000` fallback was used. FECS never responded.
- `native-hello` spins in userspace (state `R`, empty kernel stack);
  `nvidia_rs_rtN` kthreads are parked in `nv_rs_runtime_park_wait`
  (normal parked state, see `docs/RUNTIME_KTHREAD_STATES.md`). First-open
  itself returns; the GPU engines are never activated, so libcuda polls
  forever. This is not a kernel hang.

## Stock facts `[D]` (REA 7.2.0 / Ghidra, `nv-kernel.o_binary` 580.178.04)

- `_nv016888rm` is only a bundle accessor returning `&DAT_01143150`;
  the SEC2 ACR load is dispatched through the OBJACR vtable.
- `_nv000283rm`'s tail is trivial: vtable `+0x788` is one of
  `_nv031063rm`/`_nv031064rm`/`_nv031065rm` (register reads only) followed
  by `+0x780` (`_nv031066rm`–`_nv031069rm`: PMC writes only). No GR/FECS
  activation happens there.
- `_nv024078rm` (posted branch of `_nv030186rm`) iterates an object
  table calling `_nv049230rm`; not an engine start.
- The REA-faithful PMU HS launch (`_nv052043rm`, used by
  `acr_unload::launch` / `gp104_devinit_on_pmu`) drives the Devinit
  image and POST works. The SEC2 ACR path in
  `adapter_start.rs::run_legacy_acr_hs_falcon` is a separate hand-rolled
  MMIO loader, not that machinery.

## Correction (REA, second session)

The header-word diagnostic (beastop, trial admission, reverted) decoded
the tag `0x18` layout record as nine dwords:

```
[0, 1, 0x2b00, 16, 1, 1, 0x2a00, 1, 0]
```

`_nv016905rm` unpacks the image (tags `0x26`/`0x23`) and the layout
record (tags `0x1a`/`0x18`) via `_nv012101rm` into a struct, then
`_nv016741rm` (the HS runner) places the signature (`_nv016965rm`) and
launches through **PMU `+0x2e0` (`_nv052043rm`)** — the same
bootloader-launch machinery as Devinit — not via direct SEC2 IMEM
MMIO. `layout[2]` (`0x2b00`) is the in-image offset of the 0x78-byte
region descriptor (`image + 0x200 + layout[2]`, matching
`acr_load::run_hs`).

So `run_legacy_acr_hs_falcon`'s direct-SEC2-IMEM approach is the wrong
mechanism, not just a field-layout bug. The fix is to route the GP10x
ACR HS through the `acr_unload::launch` path (PMU `+0x2e0`) with the
bundle prepared like `nvdec_hs_run::prepare_tagged` / `acr_load::run_hs`
(image + layout + signature placement + region-descriptor gather).

## Hypothesis (unverified, superseded by the correction above)

The HS halts with mailbox0 = 0, so the SEC2 HS either failed
authentication/startup or expected a different input. Suspects in
`run_legacy_acr_hs_falcon`, in order:

1. The 36-byte header fields at offsets `16` and `28`/`32` are never
   loaded; the loader loads only `os_code`/`os_data`/`app_code` and
   never an `app_data` section into DMEM.
2. IMEM tag (`0x188`) is only written at 256-byte boundaries, not at
   word 0 when `dst_off % 256 != 0` (cf. `falcon_imem::load`, which
   writes the tag at word 0 and every 64 words).
3. No `CPUCTL_ALIAS` handling (cf. `acr_load.rs` `_nv028764rm`).

## Next implementation steps (before any hardware run)

1. **Pivot: implement the Load, not the Unload.** `_nv016931rm` →
   `_nv016741rm` (type 0/3/4, PMU `+0x2e0` launch with region
   gather via OBJACR `+0x110` / `_nv016753rm`) is the first-open
   ACR Load. `_nv016972rm` (type 6) is the Unload (clears protected
   regions); `load_gp10x` currently implements the Unload, which is
   why FECS never starts. Model the type-0 bundle getters
   (OBJACR `+0x270`/`+0x210`/`+0x200`) for GP102..GP108 in
   `_nv016731rm`/`_nv005947rm`, then port `acr_load::run_hs`
   (GV100, type 1) to GP10x (bundle `0x1143150`, type 0).
2. With the Load running, address FECS start and GR golden-context
   load for GP10x, which do not exist in the tree
   (`gr_bringup.rs` / `pmu_bringup.rs` are GV100-only).

## Type-0 launch attempt (guest evidence)

`load_gp10x_type0` runs the launch and times out (`0x65`, ~4 s longer
than the type-6 no-op). Root cause confirmed in REA: `_nv052043rm`
calls `_nv052341rm` only when the launch flag `param_7` is set
(type 0: `(1, 2, 1, 1, 1)`; type 6: `param_7 = 0`, skipped).
`_nv052341rm` → `_nv026096rm` maps the image allocation (param_10)
into the PMU's BAR2 address space (MemorySystem `+0x120`, request
struct `0x168` bytes) and returns the VA; the boot loader then reads
the image at `VA + layout[2]`. `acr_unload::launch` skips this
mapping (it relies on the descriptor's bus address, correct for
type 6/Devinit). Remaining work: Pascal PMU vaspace binding
(`mmu::bar2_setup` equivalent of `acr_load_bar2.rs`), the
`_nv052341rm` mapping as a new `Services` method, the `_nv016753rm`
region gather, and the `acrExecuteHsBin_IMPL` region-copy loop
(`_nv043739rm`/`_nv052695rm`/`_nv043773rm`).

## Also fixed this session

- `acr_wpr_region::data` now reads until the low nibble echoes the
  index (`_nv016948rm`); a single read returns the previously
  latched entry. The adapter_start WPR1 query is skipped for SEC2
  targets so `_nv016925rm` is the first WPR_INFO access.
