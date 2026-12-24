# GP104 type-0 PMU launch: unpublished vaspace instead of a BAR2 mapping

## What the stock driver does (REA, 580.178.04)

- `_nv016931rm` computes the image type for `_nv016741rm`: with
  `OBJACR+0x388` clear and `OBJACR+0x37f` clear, type 0 (type 4 when
  `GPU+0x4de4` is set). The PMU branch of `_nv016741rm` is taken when
  `OBJACR+0x37f` is clear; it calls PMU `+0x2e0` (`_nv052043rm`)
  with flags `(1, 2, 1, 1, 1)`.
- `_nv052043rm` maps the image allocation into the PMU address space
  via `_nv052341rm` whenever the launch flag `param_7` is set (it is
  always 1 from `_nv016741rm`), then writes the mapped VA into the
  boot descriptor `+0x24` (and `data + VA` into `+0x40`) and calls
  `_nv052272rm`.
- `_nv052272rm` programs PMU DMA base `0x54` from
  `_nv043721rm(memdesc, 1, 0)` of the PMU `+0xc20` object's
  `+0x88` memdesc, with cache bits from its `+0x60` field and the
  `0x40000000` bit; the `0x48`/`0x90` enables are gated on Falcon
  `+0x3af` being clear. The DMA base is therefore a vaspace instance
  address, not the image bus address.
- `_nv052341rm` → `_nv026096rm` is the generic MemoryManager map
  (vaspace creation via `_nv060473rm`/`_nv060459rm`, page-table
  install via `_nv013209rm`). A faithful port needs Pascal BAR2
  binding and the vaspace stack.
- `_nv040837rm` (the PDB HAL) builds the PDB from a memdesc: the
  low word carries the root page address, aperture bits from
  `_nv040815rm`, version 2 (`0x400`) and 64 KiB pages (`0x800`).
  The aperture is memdesc-driven, not fixed to Video.

## What this change does

Instead of `_nv052341rm`/`_nv026096rm`, `run_image` for image type 0
builds an unpublished PMU vaspace in the same system-memory DMA
allocation as the image (six 4 KiB pages appended, page-aligned):

- `build_pmu_vaspace` in `src/nvidia/src/gpu/acr_unload.rs`: the
  Falcon space of `mmu::gp106_sec2::Mapping::prepare` (instance with
  PDB at `0x208`, root, PD2, PD1, dual PD0, PT), with the PDB and
  PTE apertures set to SystemCoherent and the PTEs mapping VA
  `0x1000`.. to the image bus address. Encoded with the existing
  `mmu::ramin::encode_pdb` and `mmu::encode_pte(Architecture::Pascal)`.
- The boot descriptor carries VAs at `+0x24` and `+0x40` (was: bus
  address); the allocation is enlarged by the six pages.
- `launch` programs the DMA base (`_nv052272rm` form) after the
  resets, from the instance page bus address, gated on `byte_3af`.
- `gp10x_acr_load` allocates the 24 KiB vaspace storage with
  `HeapBuf` (caller-owned, no stack frame) and passes it in.

Deviation, stated plainly: the stock tables live in framebuffer
memory inside a BAR2-bound vaspace; here they live in the system
DMA allocation. Whether the GP104 PMU MMU accepts a SystemCoherent
root is an empirical question for the guest trial — the encoding
itself is REA-derived, the placement is the deviation.

## Prior attempts (guest evidence)

- Type 6 (`_nv016972rm` Unload) via PMU: PMU halted, status 0.
- Type 0 with bus address in the DMA base: `44490005 00000065`
  (timeout) in `/var/tmp/manual-vfio-both-20261224-173640.log`.
- Type 0 with no DMA-base programming: also `0x65` timeout.

## Next

Guest trial of this change; expect `44490005 00000000` if the
vaspace is accepted. If it still times out, the root aperture or
the `byte_37f`/`GPU+0x4de4` type selection is wrong, or the HS
needs the `_nv016753rm` region gather / `acrExecuteHsBin_IMPL`
region-copy loop (still skipped).
