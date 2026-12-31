//! GV100 Cold-POST / VBIOS Devinit on PMU (`_nv031121rm`, `_nv037435rm`,
//! `_nv000287rm`, `_nv000288rm`, `_nv000286rm` → `_nv052043rm`).
//!
//! The caller's normal-path admission requires scratch 0 bit 0 clear and
//! `read32(0x2240c)` bit 1 clear; this module then rechecks `0x2240c`. If that
//! posted bit is set (e.g., warm bare-metal boot), this is a strict no-op.
//! Otherwise it reads 256 KiB of PROM (`0x300000`), extracts signed Devinit HS
//! IMEM + DMEM/tables/scripts, packs them into two 32 KiB coherent DMA buffers,
//! and executes them on the PMU Falcon via `acr_unload::launch` (`_nv052043rm`).
use core::{ffi::c_void, mem, ptr::NonNull, slice};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{Backend, BackendError, Backing, DeviceMapping},
    gpu::{
        acr_load::{self, DescriptorRequest},
        acr_unload, acr_wpr_region, bus_stage, clock_gating, clock_gating_providers as providers,
        firmware_unpack::Workspace,
        nvdec_hs_inputs as constructed,
        nvdec_hs_run::{self as flcn, GpuFlags},
        registers::RegisterIo,
        rom, rom_validate,
        vbios_devinit::{self, PascalDevinitChip, GV100_DEVINIT_PROM_BYTES},
    },
};

use nv_rs_core::gpu::timer::init as timer_init;

use crate::gpu::DevinitProgress;
use crate::{
    dma::LinuxDma,
    firmware_pack::LoadedPack,
    gpu::LockedGpuRegisters,
    rom_acquire::{read_acpi_rom_chunk, AcpiRomReadError},
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
    fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
}

const NOTE_STAGE: u32 = 0x4449_0001;
const NOTE_POST_REG: u32 = 0x4449_0002;
const NOTE_FB_RANGE: u32 = 0x4449_0003;
const NOTE_STATUS: u32 = 0x4449_0004;
/// Same code as the GV100-Stages timer note in `adapter_start.rs`, so a clean Pascal PTIMER
/// seed on this legacy path reads `0x00000000` and any failure reads `0x8000xxxx` in dmesg.
const NOTE_TIMER_INIT: u32 = 0x544d_0001;
const NOTE_ROM_SOURCE: u32 = 0x4449_0005;
/// GP10x ACR load (`_nv016972rm`) executed status, or `0x8000_00xx`
/// with the error code when preparation or the load refused.
const NOTE_ACR_GP10X: u32 = 0x4449_0006;
/// Vaspace table write readback: PDB low word, first directory entry,
/// and a failure code (0x8000_00xx) when the readback itself fails.
const NOTE_VASPACE_PDB: u32 = 0x4449_0016;
const NOTE_VASPACE_DIR: u32 = 0x4449_0017;
const NOTE_VASPACE_READBACK: u32 = 0x4449_0018;

const DMA_BUF_BYTES: usize = 0x8000;

fn finish_gv100_devinit_dma(
    guard: &mut LockedGpuRegisters,
    dma: LinuxDma,
    code_backing: Backing,
    code_map: DeviceMapping,
    data_backing: Backing,
    data_map: DeviceMapping,
    dma_addresses_published: bool,
) -> Result<(), i32> {
    if !dma_addresses_published {
        return release_gv100_devinit_dma(dma, code_backing, code_map, data_backing, data_map);
    }
    let halted = guard.read(acr_load::PMU_BASE + flcn::CPUCTL).is_ok_and(flcn::cpuctl_is_halted);
    if !halted {
        let pci = guard.pci_token();
        guard.retain_devinit_dma(dma);
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 0x8000_0003) };
        return Err(-5);
    }

    release_gv100_devinit_dma(dma, code_backing, code_map, data_backing, data_map)
}

fn release_gv100_devinit_dma(
    mut dma: LinuxDma,
    code_backing: Backing,
    code_map: DeviceMapping,
    data_backing: Backing,
    data_map: DeviceMapping,
) -> Result<(), i32> {
    let _ = dma.unmap(&data_backing, &data_map);
    let _ = dma.release(&data_backing);
    let _ = dma.unmap(&code_backing, &code_map);
    let _ = dma.release(&code_backing);
    let _ = dma.close();
    Ok(())
}
const SCRATCH_BYTES: usize = 0x2000;
const MAX_IMEM_WORDS: u32 = 0x4000;
const PCI_COMMAND: u32 = 0x8_8004;
/// Apply the PR's normal-path scratch-0 and posted-bit admission checks.
///
/// The caller reads scratch 0 before 0x2240c. A BAR read error fails closed;
/// stock exposes no matching error channel, and all-ones has bit 0 set. Stock
/// can instead use cached GPU+0x929 when OBJVBIOS+0x1728 is set: cached 1 with
/// live scratch bit 0 clear can make stock skip while this gate admits, but
/// the only known writer sets that flag after the first `_nv000790rm` gate.
/// The unmodelled display refinement can only clear a live 1, so omitting it
/// can only refuse where stock launches. No hardware report observed 0x1580
/// on a cold card.
#[inline]
pub(crate) fn cold_post_needed(
    scratch0: Result<u32, i32>,
    post_reg: Result<u32, i32>,
) -> bool {
    matches!(scratch0, Ok(word) if word & 1 == 0)
        && matches!(
            post_reg
                .ok()
                .and_then(vbios_devinit::decode_devinit_posted_word),
            Some(false)
        )
}

pub(crate) fn cold_post_required(
    scratch0: Result<u32, i32>,
    post_reg: Result<u32, i32>,
    progress: DevinitProgress,
) -> bool {
    cold_post_needed(scratch0, post_reg) || progress == DevinitProgress::PostUnconfirmed
}

pub(crate) struct HeapBuf {
    ptr: NonNull<u8>,
    len: usize,
}

impl HeapBuf {
    pub(crate) fn alloc(len: usize) -> Option<Self> {
        // SAFETY: `nv_rs_clock_store_alloc` returns either null or a freshly allocated,
        // heap-aligned buffer of at least `len` bytes that must be freed with `nv_rs_clock_store_free`.
        let p = unsafe { nv_rs_clock_store_alloc(len) } as *mut u8;
        let ptr = NonNull::new(p)?;
        let mut buf = Self { ptr, len };
        nv_rs_core::le::idx::zero(buf.as_mut_slice());
        Some(buf)
    }
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` points to a live allocation of `self.len` bytes owned exclusively
        // by `&mut self` until `Drop`.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to a live, initialized allocation of `self.len` bytes owned
        // by `self` until `Drop`.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for HeapBuf {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by `nv_rs_clock_store_alloc` and `Drop::drop` runs
        // once with exclusive ownership.
        let _ = unsafe { nv_rs_clock_store_free(self.ptr.as_ptr() as *mut c_void) };
    }
}

pub(crate) struct DevinitIo<'a, R = LockedGpuRegisters> {
    pub(crate) guard: &'a mut R,
    monotonic_timeout: bool,
    /// System-memory allocation for the GP10x ACR image (`_nv016972rm`).
    dma: Option<LinuxDma>,
    image: Option<(Backing, DeviceMapping)>,
    /// Framebuffer instance location for the GP10x type-0 PMU
    /// vaspace tables, written through the PRAMIN window.
    vaspace_fb: Option<u64>,
    /// PCI token for diagnostic notes, set only by the GP10x ACR
    /// load path; null where no note is emitted.
    pci: *mut c_void,
}

impl<'a, R> DevinitIo<'a, R> {
    pub(crate) fn new(guard: &'a mut R) -> Self {
        Self {
            guard,
            monotonic_timeout: true,
            dma: None,
            image: None,
            vaspace_fb: None,
            pci: core::ptr::null_mut(),
        }
    }
}

impl<R: RegisterIo> DevinitIo<'_, R> {
    fn system_memory(&mut self, bytes: u64) -> Option<(Backing, DeviceMapping)> {
        let dma = self.dma.as_mut()?;
        let backing = dma.allocate(bytes.max(1), 0x1000).ok()?;
        match dma.map(&backing) {
            Ok(mapping) => Some((backing, mapping)),
            Err(_) => {
                let _ = dma.release(&backing);
                None
            }
        }
    }
    fn system_release(&mut self, memory: (Backing, DeviceMapping)) {
        if let Some(dma) = self.dma.as_mut() {
            let _ = dma.unmap(&memory.0, &memory.1);
            let _ = dma.release(&memory.0);
        }
    }
}

impl<R: RegisterIo> RegisterIo for DevinitIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read32(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write32(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

impl<R: RegisterIo> nv_rs_core::gpu::gr_level::FuseDiagnostics for DevinitIo<'_, R> {
    // stock divergence SD-3368: DevinitIo has no Notes sink; omit stock's `_nv029045rm` JTAG assertion log.
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl<R: RegisterIo> clock_gating::Services for DevinitIo<'_, R> {
    fn feature_state(&mut self, _feature: u32, _descriptor: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn record_feature(
        &mut self,
        _feature: u32,
        _descriptor: u32,
        _flag: bool,
    ) -> Result<(), NvStatus> {
        Ok(())
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn timeout_start_default(microseconds: u32) -> u64 {
    let mut clock = crate::clock::LinuxClock;
    let duration = if microseconds == 0 {
        4_000_000_000
    } else {
        u64::from(microseconds) * 1000 + clock.tick_resolution_ns()
    };
    clock.monotonic_ns().saturating_add(duration)
}

fn timeout_check_default(token: &mut u64) -> NvStatus {
    if crate::clock::LinuxClock.monotonic_ns() >= *token {
        flcn::TIMEOUT
    } else {
        NvStatus::OK
    }
}

impl<R: RegisterIo> flcn::Io for DevinitIo<'_, R> {
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        // SAFETY: `nv_rs_os_busy_us` performs a stateless microsecond delay with no pointer arguments.
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        Ok(timeout_start_default(microseconds))
    }
    fn timeout_check(&mut self, token: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(timeout_check_default(token))
    }
    fn fifo_lookup(&mut self, _: u32, _: u32, _: u32) -> Result<Result<u32, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(constructed::GV100_VBIOS_SLOT_270)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

impl<R: RegisterIo> acr_wpr_region::Services for DevinitIo<'_, R> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn log_region(&mut self, _: u32, _: u32, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

/// PRAMIN window access over the Devinit register handle.
struct PraminRegisters<'a, R> {
    guard: &'a mut R,
}
impl<R: RegisterIo> nv_rs_core::mmu::pramin::Registers for PraminRegisters<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(&mut *self.guard, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(&mut *self.guard, offset, value)
    }
}

/// Write `bytes` to framebuffer `address` through PRAMIN and flush
/// `NV_PBUS_FB_FLUSH` (`0x70000`) so the data is visible in VRAM before
/// any Falcon reads it.
#[inline(never)]
fn pramin_write_and_flush<R: RegisterIo>(
    guard: &mut R,
    address: u64,
    bytes: &[u8],
) -> Result<(), NvStatus> {
    use nv_rs_core::mmu::pramin::Registers as _;
    let mut window = nv_rs_core::mmu::pramin::Window::new();
    let mut io = PraminRegisters { guard };
    window
        .write(&mut io, address, bytes)
        .map_err(|_| NvStatus(0xffff))?;
    io.write32(nv_rs_core::mmu::bar2_setup::FLUSH, 1)?;
    for _ in 0..10_000u32 {
        let v = io.read32(nv_rs_core::mmu::bar2_setup::FLUSH)?;
        if v != u32::MAX && (v & 3) == 0 {
            return Ok(());
        }
    }
    Err(NvStatus(0x65))
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn stage_gp104_wpr_shadow(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    ws: &mut Workspace,
    vram_bytes: u64,
) -> Option<(nv_rs_core::gpu::gp106_acr::WprRegion, Option<u64>)> {
    use nv_rs_core::gpu::wpr_blob;
    const WPR_BYTES: u32 = 0x10_0000;
    if vram_bytes < 64 * 1024 * 1024 {
        return None;
    }
    let nvdec_select_word = guard.read(0x2_1644).ok();
    let scratch_len = wpr_blob::Firmware::Gp104
        .scratch_bytes(pack, nvdec_select_word)
        .ok()?;
    let primary = vram_bytes.saturating_sub(2 * 1024 * 1024) & !0x1_ffff;
    let shadow = primary.checked_sub(u64::from(WPR_BYTES))?;
    let mut wpr_scratch = HeapBuf::alloc(scratch_len)?;
    let mut wpr_blob_buf = HeapBuf::alloc(WPR_BYTES as usize)?;
    let inputs = wpr_blob::Inputs {
        region_base: primary,
        pmu_debug_word: guard.read(0x10_ac08).ok()?,
        pmu_hwcfg: guard.read(0x10_a108).ok()?,
        sec2_hwcfg: guard.read(0x8_7108).ok()?,
        nvdec_select_word,
    };
    let composed_buf = HeapBuf::alloc(mem::size_of::<wpr_blob::Composed>())?;
    if (composed_buf.ptr.as_ptr() as usize) % mem::align_of::<wpr_blob::Composed>() != 0 {
        return None;
    }
    // SAFETY: buffer slice is derived from a live validated backing allocation for this bring-up call.
    let composed = unsafe {
        let composed = composed_buf.ptr.as_ptr().cast::<wpr_blob::Composed>();
        (&raw mut (*composed).total_bytes).write(0);
        (&raw mut (*composed).count).write(0);
        (&raw mut (*composed).request.logical_bytes).write(0);
        (&raw mut (*composed).request.allocation_bytes).write(0);
        (&raw mut (*composed).request.alignment).write(0);
        (&raw mut (*composed).request.attributes).write([0, 0]);
        for index in 0..wpr_blob::MAX_CLIENTS {
            (&raw mut (*composed).clients[index]).write(None);
        }
        &mut *composed
    };
    if wpr_blob::Firmware::Gp104
        .compose_into(
            pack,
            &inputs,
            ws,
            wpr_scratch.as_mut_slice(),
            wpr_blob_buf.as_mut_slice(),
            composed,
        )
        .is_err()
    {
        return None;
    }
    let len = composed.total_bytes as usize;
    let region_bytes = composed.request.allocation_bytes;
    if len == 0 || len > WPR_BYTES as usize || region_bytes == 0 || region_bytes > WPR_BYTES {
        return None;
    }
    if pramin_write_and_flush(guard, primary, &wpr_blob_buf.as_mut_slice()[..len]).is_err() {
        return None;
    }
    if pramin_write_and_flush(guard, shadow, &wpr_blob_buf.as_mut_slice()[..len]).is_err() {
        return None;
    }
    let nvdec_wpr_addr = composed
        .clients
        .iter()
        .flatten()
        .find(|c| c.falcon_id == wpr_blob::FALCON_NVDEC)
        .map(|c| primary + u64::from(c.placement.image_offset));
    Some((
        nv_rs_core::gpu::gp106_acr::WprRegion {
            primary,
            shadow,
            bytes: region_bytes,
            attributes: [0xc, 0xc],
        },
        nvdec_wpr_addr,
    ))
}

#[cfg(not(nv_rs_edu_guest))]
struct Sec2AcrIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    sec2: nv_rs_core::gpu::gp106_sec2_inputs::Sec2,
    hs_image_fb: u64,
    hs_image_bytes: u32,
    vaspace_fb: u64,
    vaspace_buf: &'a mut [u8],
}

#[cfg(not(nv_rs_edu_guest))]
impl RegisterIo for Sec2AcrIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard.write(offset, value).map_err(|_| NvStatus(0xffff))
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl clock_gating::Services for Sec2AcrIo<'_> {
    fn feature_state(&mut self, _feature: u32, _descriptor: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn record_feature(
        &mut self,
        _feature: u32,
        _descriptor: u32,
        _flag: bool,
    ) -> Result<(), NvStatus> {
        Ok(())
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl flcn::Io for Sec2AcrIo<'_> {
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        Ok(timeout_start_default(microseconds))
    }
    fn timeout_check(&mut self, token: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(timeout_check_default(token))
    }
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        match (input_type, input, output_type) {
            (0, acr_load::SEC2_ENGINE, 8) => Ok(Ok(self.sec2.mc_engine)),
            (8, engine, 6) if engine == self.sec2.mc_engine => {
                Ok(Ok(u32::from(self.sec2.reset_bit)))
            }
            _ => Err(NvStatus::NOT_SUPPORTED),
        }
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl acr_load::Services for Sec2AcrIo<'_> {
    type Descriptor = u32;
    fn descriptor_create(
        &mut self,
        request: DescriptorRequest,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        Ok(Ok(if request.bytes > 0x1000 { 1 } else { 2 }))
    }
    fn descriptor_allocate(
        &mut self,
        _: u32,
        tag: u32,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        match tag {
            acr_load::TAG_HS_IMAGE => Ok(Ok(self.hs_image_fb)),
            acr_load::TAG_INSTANCE => Ok(Ok(self.vaspace_fb)),
            _ => Err(NvStatus::NOT_SUPPORTED),
        }
    }
    fn descriptor_free(&mut self, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn descriptor_destroy(&mut self, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn map(&mut self, _: u32, _: u32) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn unmap(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn transfer_begin(&mut self, _: u32, _: u32) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn transfer_end(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn store_words(&mut self, _: u32, _: u64, _: &[u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_to(&mut self, _: u32, offset: u64, source: &[u8]) -> Result<(), NvStatus> {
        pramin_write_and_flush(self.guard, self.hs_image_fb.wrapping_add(offset), source)
    }
    fn copy_from(&mut self, _: u32, _: u64, _: &mut [u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn fill(&mut self, _: u32, _: u8) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn os_flush(&mut self, _: u32, _: u64) -> Result<(), NvStatus> {
        Ok(())
    }
    fn copy_buffer(&mut self, _: u64) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.guard
            .write(nv_rs_core::mmu::bar2_setup::FLUSH, 1)
            .map_err(|_| NvStatus(0xffff))?;
        for _ in 0..10_000u32 {
            let v = self
                .guard
                .read(nv_rs_core::mmu::bar2_setup::FLUSH)
                .map_err(|_| NvStatus(0xffff))?;
            if v != u32::MAX && (v & 3) == 0 {
                return Ok(());
            }
        }
        Err(NvStatus(0x65))
    }
    fn address_space_create(&mut self, _: u64, _: u64, _: u64) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn address_space_pin(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn instance_block_init(&mut self, _: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn page_size(&mut self, _: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    #[inline(never)]
    fn address_space_map(&mut self, _: u32, _: u64) -> Result<Result<u64, NvStatus>, NvStatus> {
        let base = self.vaspace_fb;
        let pages = [
            base,
            base + 0x1000,
            base + 0x2000,
            base + 0x3000,
            base + 0x4000,
            base + 0x5000,
        ];
        let mapping =
            nv_rs_core::mmu::gp106_sec2::Mapping::new(pages, self.hs_image_fb, self.hs_image_bytes)
                .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        mapping
            .prepare(self.vaspace_buf)
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        pramin_write_and_flush(self.guard, base, self.vaspace_buf)?;
        Ok(Ok(nv_rs_core::mmu::gp106_sec2::VA))
    }
    fn address_space_unmap(&mut self, _: u64, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_unpin(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_destroy(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_1e70_slot_100(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn lpwr_slot_178(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_238(&mut self, _: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn vbios_slot_240(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
    fn pmu_slot_508(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn pmu_slot_2f8_status(&mut self, _: NvStatus) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_check(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_gp104_sec2_acr(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    ws: &mut Workspace,
    region: nv_rs_core::gpu::gp106_acr::WprRegion,
    pci: *mut c_void,
) -> Result<u32, i32> {
    use nv_rs_core::gpu::{gp106_acr, gp106_sec2_inputs};
    let sec2 = match gp106_sec2_inputs::read(guard) {
        Ok(sec2) => sec2,
        Err(err) => {
            let code = match err {
                gp106_sec2_inputs::Error::Register(_) => 0x8000_00e1,
                gp106_sec2_inputs::Error::Pbdma => 0x8000_00e2,
                gp106_sec2_inputs::Error::Format => 0x8000_00e3,
                gp106_sec2_inputs::Error::Absent => 0x8000_00e4,
                gp106_sec2_inputs::Error::Changed => 0x8000_00e5,
            };
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, code) };
            return Ok(code);
        }
    };
    let hs_len = gp106_acr::scratch_bytes(pack).map_err(|_| -22)?;
    let loader_len = gp106_acr::loader_scratch_bytes(pack).map_err(|_| -22)?;
    let mut hs_scratch = HeapBuf::alloc(hs_len).ok_or(-12)?;
    let mut loader_scratch = HeapBuf::alloc(loader_len).ok_or(-12)?;
    let mut vaspace_buf = HeapBuf::alloc(nv_rs_core::mmu::gp106_sec2::STORAGE_BYTES).ok_or(-12)?;
    let image = match gp106_acr::prepare(guard, pack, ws, hs_scratch.as_mut_slice()) {
        Ok(Ok(image)) => image,
        Ok(Err(status)) => return Ok(status.0),
        Err(_) => return Ok(0x8000_00f1),
    };
    if gp106_acr::patch_wpr(image.bytes, image.layout, region).is_err() {
        return Ok(0x8000_00f2);
    }
    let hs_image_fb = region.shadow.saturating_sub(0x4_0000) & !0xfff;
    let sec2_vaspace_fb = hs_image_fb.saturating_sub(0x1_0000) & !0xfff;
    let hs_image_bytes = image.bytes.len() as u32;
    let mut falcon = acr_load::gv100_sec2(0);
    let mut state = acr_load::Sec2State::default();
    let inputs = acr_load::RunInputs {
        properties: acr_load::Properties::GV100_CPU_COPY,
        gpu: GpuFlags {
            byte_915: true,
            byte_917: false,
            byte_918: false,
            byte_919: false,
            byte_926: false,
        },
        mc_present: true,
        gpu_91c: false,
        gpu_997: false,
        gpu_1e70_108: false,
        lpwr_234: false,
        instance_space: acr_load::SPACE_FRAMEBUFFER,
        stale: [0; 3],
        max_imem_words: 0x1_0000,
    };
    let code = {
        let mut io = Sec2AcrIo {
            guard,
            sec2,
            hs_image_fb,
            hs_image_bytes,
            vaspace_fb: sec2_vaspace_fb,
            vaspace_buf: vaspace_buf.as_mut_slice(),
        };
        match acr_load::run_hs_gp10x(
            &mut io,
            pack,
            ws,
            loader_scratch.as_mut_slice(),
            &image,
            &mut falcon,
            &mut state,
            &inputs,
        ) {
            Ok(status) => status.0,
            Err(acr_load::Error::Provider(s)) => 0x8001_0000 | (s.0 & 0xffff),
            Err(acr_load::Error::Buffer) => 0x8002_0000,
            Err(acr_load::Error::Layout) => 0x8003_0000,
            Err(acr_load::Error::Falcon(_)) => 0x8004_0000,
            Err(acr_load::Error::Unsupported(_)) => 0x8005_0000,
            Err(acr_load::Error::Changed(_)) => 0x8006_0000,
            Err(acr_load::Error::Signature(_)) => 0x8007_0000,
        }
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe {
        nv_rs_bringup_note(
            pci,
            0x4449_0016,
            (u32::from(sec2.reset_bit) << 8) | sec2.mc_engine,
        );
    }
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, code) };
    if let Ok(cpuctl) = guard.read(acr_load::SEC2_BASE + 0x100) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0010, cpuctl) };
    }
    if let Ok(mailbox) = guard.read(acr_load::SEC2_BASE + 0x040) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0011, mailbox) };
    }
    if let Ok(mailbox1) = guard.read(acr_load::SEC2_BASE + 0x044) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0017, mailbox1) };
    }
    if let Ok(idlestate) = guard.read(acr_load::SEC2_BASE + 0x04c) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0018, idlestate) };
    }
    if let Ok(wpr_start) = guard.write(0x100_cd4, 2).and_then(|()| guard.read(0x100_cd4)) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0022, wpr_start) };
    }
    if let Ok(wpr_end) = guard.write(0x100_cd4, 3).and_then(|()| guard.read(0x100_cd4)) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0023, wpr_end) };
    }
    if let Ok(fecs_sctl) = guard.read(0x40_9240) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0024, fecs_sctl) };
    }
    if let Ok(pmu_sctl) = guard.read(0x10_a240) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0025, pmu_sctl) };
    }
    if let Ok(gpccs_sctl) = guard.read(0x41_a240) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0027, gpccs_sctl) };
    }
    if let Ok(ctxsw_rst) = guard.read(0x40_9614) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0028, ctxsw_rst) };
    }
    if let Ok(pmu_cpuctl) = guard.read(0x10_a100) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0029, pmu_cpuctl) };
    }
    Ok(code)
}

/// Start eager-bootstrapped FECS and GPCCS LS Falcons after GP104 ACR Load
/// (`_nv027343rm` + `_nv028391rm` non-lazy path) and report mailbox notes.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn start_gp104_fecs_gpccs(guard: &mut LockedGpuRegisters, pci: *mut c_void) {
    let wpr_start = guard
        .write(0x100_cd4, 2)
        .and_then(|()| guard.read(0x100_cd4))
        .unwrap_or(0);
    let wpr_end = guard
        .write(0x100_cd4, 3)
        .and_then(|()| guard.read(0x100_cd4))
        .unwrap_or(0);
    let fecs_sctl = guard.read(0x40_9240).unwrap_or(0);
    let fecs_bootvec = guard.read(0x40_9104).unwrap_or(0);
    let gpccs_sctl = guard.read(0x41_a240).unwrap_or(0);
    let ctxsw_rst = guard.read(0x40_9614).unwrap_or(0);
    // SAFETY: `nv_rs_bringup_note` takes only the valid device pointer and scalar integers.
    unsafe {
        nv_rs_bringup_note(pci, 0x4449_0022, wpr_start);
        nv_rs_bringup_note(pci, 0x4449_0023, wpr_end);
        nv_rs_bringup_note(pci, 0x4449_0024, fecs_sctl);
        nv_rs_bringup_note(pci, 0x4449_0026, fecs_bootvec);
        nv_rs_bringup_note(pci, 0x4449_0027, gpccs_sctl);
        nv_rs_bringup_note(pci, 0x4449_0028, ctxsw_rst);
    }
    let _ = guard.write(0x40_9840, 0);
    let _ = guard.write(0x40_9800, 0);
    if let Ok(v) = guard.read(0x40_910c) {
        let _ = guard.write(0x40_910c, v & !1);
    }
    let _ = guard.write(0x40_9a20, 0x8000_0002);
    let _ = guard.write(0x40_9130, 2);
    let _ = guard.write(0x41_a130, 2);
    let mut mb0 = guard.read(0x40_9800).unwrap_or(0);
    for _ in 0..1000u32 {
        if mb0 == 1 {
            break;
        }
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(100) };
        mb0 = guard.read(0x40_9800).unwrap_or(0);
    }
    let mb6 = guard.read(0x40_9818).unwrap_or(0);
    let fecs_cpuctl = guard.read(0x40_9100).unwrap_or(0);
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe {
        nv_rs_bringup_note(pci, 0x4449_0020, mb0);
        nv_rs_bringup_note(pci, 0x4449_0021, mb6);
        nv_rs_bringup_note(pci, 0x4449_0025, fecs_cpuctl);
    }
}

impl<R: RegisterIo> acr_load::Services for DevinitIo<'_, R> {
    type Descriptor = usize;
    fn descriptor_create(
        &mut self,
        request: DescriptorRequest,
    ) -> Result<Result<usize, NvStatus>, NvStatus> {
        if request.space != acr_load::SPACE_SYSTEM || !request.contiguous || self.image.is_some() {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(match self.system_memory(request.bytes) {
            Some(memory) => {
                self.image = Some(memory);
                Ok(0)
            }
            None => Err(acr_load::NO_MEMORY),
        })
    }
    fn descriptor_allocate(&mut self, _: usize, _: u32) -> Result<Result<u64, NvStatus>, NvStatus> {
        let Some((_, mapping)) = self.image else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        Ok(Ok(mapping.address))
    }
    fn descriptor_free(&mut self, _: usize) -> Result<(), NvStatus> {
        if let Some(memory) = self.image.take() {
            self.system_release(memory);
        }
        Ok(())
    }
    fn descriptor_destroy(&mut self, _: usize) -> Result<(), NvStatus> {
        if let Some(memory) = self.image.take() {
            self.system_release(memory);
        }
        Ok(())
    }
    fn map(&mut self, _: usize, _: u32) -> Result<bool, NvStatus> {
        Ok(self.image.is_some())
    }
    fn unmap(&mut self, _: usize, _: u32) -> Result<(), NvStatus> {
        let (Some((backing, mapping)), Some(dma)) = (self.image, self.dma.as_mut()) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        dma.sync_for_device(&backing, &mapping, 0, backing.bytes)
            .map_err(|_| NvStatus(0xffff))
    }
    fn transfer_begin(&mut self, _: usize, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn transfer_end(&mut self, _: usize, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_to(&mut self, _: usize, _: u64, _: &[u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn store_words(&mut self, _: usize, offset: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        let (Some((backing, _)), Some(dma)) = (self.image, self.dma.as_mut()) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        // The PMU is held in reset or halted until the launch reads this
        // memory, and nothing else was given its address.
        // SAFETY: backing is a live DMA allocation owned by this bring-up step; offset/len are bounds-checked.
        unsafe { dma.write_backing(&backing, offset, bytes) }.map_err(|_| NvStatus(0xffff))
    }
    fn copy_from(&mut self, _: usize, _: u64, _: &mut [u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn write_vaspace_tables(&mut self, tables: &[u8]) -> Result<(), NvStatus> {
        let Some(address) = self.vaspace_fb else {
            return Err(NvStatus::NOT_SUPPORTED);
        };
        pramin_write_and_flush(&mut *self.guard, address, tables)?;
        let mut window = nv_rs_core::mmu::pramin::Window::new();
        let mut io = PraminRegisters {
            guard: &mut *self.guard,
        };
        // Diagnostic: read back the PDB low word (offset 512) and the
        // first directory entry (page 1, offset 0) so a guest log can
        // tell whether the tables landed where the DMA base points.
        if !self.pci.is_null() {
            let pci = self.pci;
            let mut probe = [0u8; 4];
            let readback = (|| -> Result<(), ()> {
                window
                    .read(&mut io, address + 512, &mut probe)
                    .map_err(|_| ())?;
                let pdb_low = nv_rs_core::le::idx::u32(&probe, 0);
                // SAFETY: `pci` is non-null and valid for the duration of the bring-up call.
                unsafe { nv_rs_bringup_note(pci, NOTE_VASPACE_PDB, pdb_low) };
                window
                    .read(&mut io, address + 0x1000, &mut probe)
                    .map_err(|_| ())?;
                let dir_entry = nv_rs_core::le::idx::u32(&probe, 0);
                // SAFETY: `pci` is non-null and valid for the duration of the bring-up call.
                unsafe { nv_rs_bringup_note(pci, NOTE_VASPACE_DIR, dir_entry) };
                Ok(())
            })();
            if readback.is_err() {
                // SAFETY: `pci` is non-null and valid for the duration of the bring-up call.
                unsafe { nv_rs_bringup_note(pci, NOTE_VASPACE_READBACK, 0x8000_0001) };
            }
        }
        Ok(())
    }
    fn fill(&mut self, _: usize, _: u8) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn os_flush(&mut self, _: usize, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_buffer(&mut self, _: u64) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_create(&mut self, _: u64, _: u64, _: u64) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_pin(&mut self) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn instance_block_init(&mut self, _: usize) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn page_size(&mut self, _: usize) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_map(&mut self, _: usize, _: u64) -> Result<Result<u64, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_unmap(&mut self, _: u64, _: usize) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_unpin(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_destroy(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_1e70_slot_100(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn lpwr_slot_178(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_238(&mut self, index: u32) -> Result<u32, NvStatus> {
        nv_rs_core::gpu::acr_inputs::vbios_slot_238(self, index)
    }
    fn vbios_slot_240(&mut self, index: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::acr_inputs::vbios_slot_240(self, index, value)
    }
    fn pmu_slot_508(&mut self) -> Result<(), NvStatus> {
        // `_nv009524rm` -> `_nv028796rm` is the Falcon debug capture. The
        // existing PMU bring-up adapter records CPUCTL only; this cold path
        // has no capture sink, so preserve the documented no-op behavior.
        Ok(())
    }
    fn pmu_slot_2f8_status(&mut self, _: NvStatus) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_check(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl<R: RegisterIo> acr_unload::Services for DevinitIo<'_, R> {
    fn power_slot_160(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn interrupt_service(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn memory_slot_f10(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_1b8(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

pub(crate) fn gp104_devinit_inputs() -> acr_unload::Inputs {
    acr_unload::Inputs {
        acr: acr_unload::AcrBytes::GV100,
        gpu: GpuFlags {
            byte_915: true,
            byte_917: false,
            byte_918: false,
            byte_919: false,
            byte_926: false,
        },
        gpu_91d: false,
        gpu_69e4: 0,
        gpu_22c0_1eb: false,
        gpu_914: false,
        gpu_252c: 0,
        // GPU+429 is not decoded for GP104; the _nv052273rm selection
        // below takes the GPU+914-clear branch. GPU+916/GPU+998 are
        // likewise undecoded: with +998 clear the InitLocked
        // _nv052295rm override does not fire.
        gpu_429: false,
        gpu_916: false,
        gpu_998: false,
        // _nv028520rm skips ICD halt when byte_3b6 is set and Devinit is not
        // yet complete (0x2240c bit 1 == 0), which is always true here.
        gpu_97c: false,
        gpu_4de4: false,
        gpu_e00: 0,
        gpu_997: false,
        mc_present: true,
        pmu_9a2: false,
        pmu_state: 0,
        gpu_1e70_108: false,
        lpwr_234: true,
        memory_8ccf: false,
        vbios_2d8: false,
        clock: clock_gating::Inputs {
            gpu_22c8: Some(clock_gating::Object22c8 {
                ptr_11c0: false,
                byte_269: false,
                byte_280: false,
                child_11d8: None,
            }),
            gpu_6d41: false,
        },
        stale: [0; 5],
        max_imem_words: MAX_IMEM_WORDS,
    }
}

#[inline(never)]
pub(crate) fn cold_post_if_needed(
    guard: &mut LockedGpuRegisters,
    firmware: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
) -> Result<(), i32> {
    if guard.devinit_progress().get() == DevinitProgress::DmaRetained {
        return Err(-5);
    }
    let pci = guard.pci_token();
    let Ok(post_reg) = guard.read(vbios_devinit::REG_DEVINIT_COMPLETED) else {
        return Err(-5);
    };
    // Keep the existing stricter-than-stock refusal for failed reads and
    // all-ones/0xbad PRI-error words at 0x2240c: stock's helper exposes no read
    // error channel and tests bit 1 without filtering those words. No hardware
    // report has observed a 0xbad word at 0x2240c.
    match vbios_devinit::decode_devinit_posted_word(post_reg) {
        None => return Err(-5),
        Some(true) => {
            if guard.devinit_progress().get() == DevinitProgress::PostUnconfirmed {
                guard.devinit_progress().set(DevinitProgress::Idle);
            }
            return Ok(());
        }
        Some(false) => {}
    }
    let retrying_unconfirmed = guard.devinit_progress().get() == DevinitProgress::PostUnconfirmed;
    if retrying_unconfirmed {
        let scratch0 = guard.read(nv_rs_core::gpu::acr_inputs::SCRATCH_BASE);
        if !cold_post_needed(scratch0, Ok(post_reg)) {
            return Err(-5);
        }
    }
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 1) };
    let Some(Ok(loaded)) = firmware else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0001) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(pack) = loaded.pack() else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0001) };
        return setup_exit(retrying_unconfirmed);
    };

    let Some(mut rom_buf) = HeapBuf::alloc(GV100_DEVINIT_PROM_BYTES) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0002) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut code_stage) = HeapBuf::alloc(DMA_BUF_BYTES) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0003) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut data_stage) = HeapBuf::alloc(DMA_BUF_BYTES) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0004) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut scratch) = HeapBuf::alloc(SCRATCH_BYTES) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0005) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(ws_buf) = HeapBuf::alloc(mem::size_of::<Workspace>()) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0006) };
        return setup_exit(retrying_unconfirmed);
    };

    // Read 256 KiB of PROM (0x300000..0x340000)
    let rom_slice = rom_buf.as_mut_slice();
    for (idx, chunk) in rom_slice.chunks_exact_mut(4).enumerate() {
        let Ok(w) = guard.read(rom::PROM_BASE + (idx as u32) * 4) else {
            // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0007) };
            return setup_exit(retrying_unconfirmed);
        };
        nv_rs_core::le::idx::put_u32(chunk, 0, w);
    }

    let img = match vbios_devinit::parse_devinit_from_rom(rom_buf.as_slice()) {
        Ok(v) => v,
        Err(_) => {
            // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0008) };
            return setup_exit(retrying_unconfirmed);
        }
    };
    let packed = match vbios_devinit::pack_devinit_buffers(
        rom_buf.as_slice(),
        &img,
        code_stage.as_mut_slice(),
        data_stage.as_mut_slice(),
    ) {
        Ok(v) => v,
        Err(_) => {
            // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0009) };
            return setup_exit(retrying_unconfirmed);
        }
    };
    let code_size = packed.code_buf_size as usize;
    let data_size = packed.data_buf_size as usize;
    if code_size == 0 || code_size > DMA_BUF_BYTES || data_size == 0 || data_size > DMA_BUF_BYTES {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0009) };
        return setup_exit(retrying_unconfirmed);
    }
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 2) };

    // SAFETY: `pci` came from the locked live GPU lease held by `guard`, and `dma` is closed or
    // retained on `guard` before this function returns.
    let Ok(mut dma) = (unsafe { LinuxDma::from_owned_pci(pci, 32) }) else {
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000a) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(code_backing) = dma.allocate(packed.code_buf_size as u64, 0x1000) else {
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000b) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(code_map) = dma.map(&code_backing) else {
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000c) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(data_backing) = dma.allocate(packed.data_buf_size as u64, 0x1000) else {
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000d) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(data_map) = dma.map(&data_backing) else {
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000e) };
        return setup_exit(retrying_unconfirmed);
    };

    // SAFETY: `code_backing` was just allocated from `dma` for `code_size` bytes and is not yet
    // visible to any device DMA.
    let dma_ready = unsafe {
        dma.write_backing(&code_backing, 0, &code_stage.as_slice()[..code_size])
            .is_ok()
    } && dma
        .sync_for_device(&code_backing, &code_map, 0, packed.code_buf_size as u64)
        .is_ok()
        // SAFETY: `data_backing` was just allocated from `dma` for `data_size` bytes and is not yet
        // visible to any device DMA.
        && unsafe {
            dma.write_backing(&data_backing, 0, &data_stage.as_slice()[..data_size])
                .is_ok()
        }
        && dma
            .sync_for_device(&data_backing, &data_map, 0, packed.data_buf_size as u64)
            .is_ok();
    if !dma_ready {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000f) };
        return setup_exit(retrying_unconfirmed);
    }

    let desc = vbios_devinit::build_pmu_bl_desc(&packed, code_map.address, data_map.address);

    // Stock nv_pci_probe enables PCI bus mastering before any Falcon DMA.
    // On a cold-reset VFIO device, PCI_COMMAND_MASTER is still 0 here.
    let pci_cmd = guard.read(PCI_COMMAND).unwrap_or(u32::MAX);
    if pci_cmd == u32::MAX {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0010) };
        return setup_exit(retrying_unconfirmed);
    }
    let master_was_on = pci_cmd & 4 != 0;
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    if !master_was_on && unsafe { nv_rs_pci_bus_master(pci, true) } != 0 {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0011) };
        return setup_exit(retrying_unconfirmed);
    }
    // _nv031068rm (GPU+0x780, called in _nv000283rm right before _nv000286rm).
    let _ = guard.write(0x1100, 0xe);
    let _ = guard.write(0x9084, 0);

    let inputs = acr_unload::Inputs {
        acr: acr_unload::AcrBytes::GV100,
        gpu: GpuFlags {
            byte_915: true,
            byte_917: false,
            byte_918: false,
            byte_919: false,
            byte_926: false,
        },
        gpu_91d: false,
        gpu_69e4: 0,
        gpu_22c0_1eb: false,
        gpu_914: false,
        gpu_252c: 0,
        gpu_429: false,
        gpu_916: false,
        gpu_998: false,
        // _nv028520rm skips ICD halt when byte_3b6 is set and Devinit is not
        // yet complete (0x2240c bit 1 == 0), which is always true here.
        gpu_97c: true,
        gpu_4de4: false,
        gpu_e00: 0,
        gpu_997: false,
        mc_present: true,
        pmu_9a2: false,
        pmu_state: 0,
        gpu_1e70_108: false,
        lpwr_234: false,
        memory_8ccf: false,
        vbios_2d8: false,
        clock: clock_gating::Inputs {
            gpu_22c8: Some(providers::GV100_OBJECT_22C8),
            gpu_6d41: false,
        },
        stale: [0; 5],
        max_imem_words: MAX_IMEM_WORDS,
    };
    let mut flcn_state = acr_unload::PmuFalcon {
        byte_3a7: false,
        byte_3aa: false,
        byte_3af: false,
        byte_3b6: false,
        byte_3bb: false,
        byte_3be: false,
        byte_28c4: false,
    };
    let mut pmu_state = acr_unload::PmuState {
        saved_mailbox: None,
        byte_42f: false,
        word_f60: acr_unload::NO_IMAGE,
        dma_addresses_published: false,
        stop_confirmed: false,
        descriptor_written: false,
    };
    // SAFETY: `ws_buf` is a uniquely owned, heap-aligned, zero-initialized allocation of
    // `size_of::<Workspace>()` bytes (`Workspace` is valid all-zero and lives for the scope of `ws`).
    let ws = unsafe { &mut *(ws_buf.ptr.as_ptr() as *mut Workspace) };
    let mut io = DevinitIo {
        guard,
        monotonic_timeout: false,
        dma: None,
        image: None,
        vaspace_fb: None,
        pci: core::ptr::null_mut(),
    };
    let res = acr_unload::gv100_devinit_on_pmu(
        &mut io,
        &pack,
        ws,
        scratch.as_mut_slice(),
        &mut flcn_state,
        &mut pmu_state,
        &inputs,
        &desc,
    );
    let st = match res {
        Ok(s) => s.0,
        Err(_) => 0x8000_00ff,
    };
    let dma_addresses_published = pmu_state.dma_addresses_published;
    let post_after = io.guard.read(vbios_devinit::REG_DEVINIT_COMPLETED);
    let fb_after = io.guard.read(0x10_0ce0).unwrap_or(0);
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_STATUS, st);
        nv_rs_bringup_note(pci, NOTE_POST_REG, post_after.unwrap_or(0));
        nv_rs_bringup_note(pci, NOTE_FB_RANGE, fb_after);
    }

    finish_gv100_devinit_dma(
        io.guard,
        dma,
        code_backing,
        code_map,
        data_backing,
        data_map,
        dma_addresses_published,
    )?;
    if st != 0
        || post_after
            .ok()
            .and_then(vbios_devinit::decode_devinit_posted_word)
            != Some(true)
    {
        if dma_addresses_published {
            guard.devinit_progress().set(DevinitProgress::PostUnconfirmed);
        }
        return Err(-5);
    }
    if retrying_unconfirmed {
        guard.devinit_progress().set(DevinitProgress::Idle);
    }
    Ok(())
}

fn setup_exit(retrying_unconfirmed: bool) -> Result<(), i32> {
    if retrying_unconfirmed {
        Err(-5)
    } else {
        Ok(())
    }
}

fn stage_devinit_dma(
    dma: &mut LinuxDma,
    bytes: &[u8],
) -> Result<(Backing, DeviceMapping), BackendError> {
    let length = bytes.len() as u64;
    let backing = dma.allocate(length, 0x1000)?;
    let mapping = match dma.map(&backing) {
        Ok(mapping) => mapping,
        Err(error) => {
            dma.release(&backing)?;
            return Err(error);
        }
    };
    // SAFETY: `backing` was just allocated from `dma` for `bytes.len()` bytes and is not yet
    // visible to any device DMA.
    let result = unsafe { dma.write_backing(&backing, 0, bytes) }
        .and_then(|()| dma.sync_for_device(&backing, &mapping, 0, length));
    if let Err(error) = result {
        dma.unmap(&backing, &mapping)?;
        dma.release(&backing)?;
        return Err(error);
    }
    Ok((backing, mapping))
}

/// The ROM's PreOS image (app 1) in a DMA context of its own, so that keeping it does not keep
/// the context of the ACR level.
pub(crate) struct StagedPreos {
    dma: LinuxDma,
    pub(crate) descriptor: [u8; 0x54],
}

impl StagedPreos {
    /// Reads the image from the PROM and builds what the launcher wants. The PMU has to be
    /// stopped: a PROM read halts a running one. Err: an errno, -2 for a ROM without the image.
    #[inline(never)]
    pub(crate) fn read(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        let first = guard.read(rom::PROM_BASE)?;
        let rom = read_prom_image(first, &mut |at| guard.read(at), &mut HeapBuf::alloc)?;
        let image = vbios_devinit::parse_preos_from_rom(rom.as_slice())
            .map_err(|_| -22)?
            .ok_or(-2)?;
        // Not shared with `gp104_cold_post`: after a failure there the GPU may have to keep the
        // context (`retain_devinit_dma`); a failure here always frees it.
        let mut code = HeapBuf::alloc(DMA_BUF_BYTES).ok_or(-12)?;
        let mut data = HeapBuf::alloc(DMA_BUF_BYTES).ok_or(-12)?;
        let (code, data) = (code.as_mut_slice(), data.as_mut_slice());
        let packed = vbios_devinit::pack_devinit_buffers(rom.as_slice(), &image, code, data)
            .map_err(|_| -22)?;
        let code = code.get(..packed.code_buf_size as usize).ok_or(-22)?;
        let data = data.get(..packed.data_buf_size as usize).ok_or(-22)?;
        // SAFETY: the lease behind `guard` is live, and its register lock is held.
        let dma = unsafe { LinuxDma::from_owned_pci(guard.pci_token(), 32) };
        let mut dma = dma.map_err(|error| error.0)?;
        let staged = stage_devinit_dma(&mut dma, code)
            .and_then(|code| Ok((code.1.address, stage_devinit_dma(&mut dma, data)?.1.address)));
        let mut staging = Self { dma, descriptor: [0; 0x54] };
        match staged {
            Ok((code, data)) => {
                staging.descriptor = vbios_devinit::build_preos_desc(&packed, image.entry, code, data);
                Ok(staging)
            }
            Err(error) => {
                // SAFETY: no address of this context was given to the device.
                unsafe { staging.release() };
                Err(error.0)
            }
        }
    }

    /// Frees the buffers. Dropping `self` instead keeps and reports them.
    /// # Safety
    /// The PMU never got their addresses, or can no longer use them.
    pub(crate) unsafe fn release(mut self) {
        // SAFETY: passed on to the caller; nothing else is in this context.
        let _ = unsafe { self.dma.force_close() };
    }
}

/// Minimal timer `Io` over the locked registers, for the legacy cold-post PTIMER seed only.
/// Only the GM107/Pascal branch of `initialize_locked_for_chip` runs here: `write_time` calls
/// `system_time` and writes `TIME_HI` then `TIME_LO`; it never reads `0x9430`, so `diagnostic`
/// is unreachable on this path and is intentionally a no-op (it must not emit a `544d00d0`).
struct LegacyTimerInit<'a> {
    registers: &'a mut LockedGpuRegisters,
    clock: crate::clock::LinuxClock,
}
impl RegisterIo for LegacyTimerInit<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl timer_init::Io for LegacyTimerInit<'_> {
    fn system_time(&mut self) -> Result<timer_init::SystemTime, NvStatus> {
        Ok(self.clock.system_time())
    }
    fn diagnostic(&mut self, _event: timer_init::Diagnostic) -> Result<(), NvStatus> {
        Ok(())
    }
}

#[inline(never)]
fn run_gp104_devinit(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    descriptor: &[u8; 0x54],
    chip: PascalDevinitChip,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut io = DevinitIo {
        guard,
        monotonic_timeout: true,
        dma: None,
        image: None,
        vaspace_fb: None,
        pci: core::ptr::null_mut(),
    };
    io.guard
        .devinit_progress()
        .set(DevinitProgress::LaunchIncomplete);
    // The chip was validated against PMC_BOOT_0 by gp104_runtime_vram before any
    // chip-specific register is programmed; GP107/GP108 take their stock sequence.
    let prepared = if chip.uses_gp107_sequence() {
        vbios_devinit::gp107_prepare_devinit(&mut io)
    } else {
        vbios_devinit::gp104_prepare_devinit(&mut io, false)
    };
    if prepared.is_err() {
        return Err(-5);
    }
    let mut falcon = acr_unload::PmuFalcon {
        byte_3b6: true,
        byte_3bb: true,
        ..acr_unload::PmuFalcon::default()
    };
    let mut pmu = acr_unload::PmuState {
        word_f60: acr_unload::NO_IMAGE,
        ..acr_unload::PmuState::default()
    };
    let inputs = gp104_devinit_inputs();
    // Rank-1 PTIMER seed on the ACTUALLY EXECUTED GP107M cold-post path. `run_gp104_devinit` is
    // reached only from `gp104_runtime_vram`'s cold-post leg (`!posted || LaunchIncomplete`), i.e.
    // exactly when needs_cold_post holds, and only for the Pascal GP10x family. Stock 580.178.04
    // seeds `TIME_HI` (0x9410) then `TIME_LO` (0x9400) ~0.7 ms before the PMU Devinit launch and
    // reads NV_PTIMER_TIME_CTRL (0x9430) ZERO times; the GV100 `program_time` instead faults on the
    // 0x9430 read (0xbad00200) and never seeds, leaving PTIMER frozen for the Devinit delays that
    // follow (Blocker #3). Route ONLY a Pascal `PMC_BOOT_0` through the existing GM107 `write_time`
    // helper (no 0x9430 read); any other/unknown arch or a failed boot0 read leaves the sequence
    // untouched, so this cannot regress non-Pascal boards. The `544d0001` note makes it observable:
    // value 0x00000000 == a clean seed, 0x8000xxxx == an error.
    let pascal_boot0 = io
        .guard
        .read(0x0)
        .ok()
        .filter(|boot0| timer_init::uses_direct_time_seed(*boot0));
    if let Some(boot0) = pascal_boot0 {
        // Cold POST: the timer object is freshly constructed (busy 0, not started), so a fresh
        // selection reaches `write_time` exactly as stock seeds a not-yet-posted board.
        let selection = timer_init::Selection {
            gpu_90b: false,
            timer_24e: false,
            gpu_998: false,
            gpu_69e4: 0,
            gpu_e01: false,
        };
        let mut state = timer_init::InitState::from_owner(0);
        let seeded = {
            let mut timer_io = LegacyTimerInit {
                registers: &mut *io.guard,
                clock: crate::clock::LinuxClock,
            };
            timer_init::initialize_locked_for_chip(&mut timer_io, &mut state, &selection, boot0)
                .map(|executed| executed.status())
        };
        let value = match seeded {
            Ok(status) => status.0,
            Err(status) => 0x8000_0000 | status.0,
        };
        // SAFETY: `pci` is the token of the locked live GPU lease held by `guard` for the whole
        // of `run_gp104_devinit`; `nv_rs_bringup_note` is a fire-and-forget dmesg log against that
        // still-valid device (same invariant as the other `nv_rs_bringup_note` calls in this fn).
        unsafe { nv_rs_bringup_note(pci, NOTE_TIMER_INIT, value) };
    }
    let result = acr_unload::gp104_devinit_on_pmu(
        &mut io,
        pack,
        workspace,
        scratch,
        &mut falcon,
        &mut pmu,
        &inputs,
        descriptor,
    );
    let halted = io.guard.read(acr_load::PMU_BASE + flcn::CPUCTL).is_ok_and(flcn::cpuctl_is_halted);
    let status = result.as_ref().map_or(0x8000_00ff, |status| status.0);
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, status) };
    if !halted {
        io.guard
            .devinit_progress()
            .set(DevinitProgress::DmaRetained);
        return Err(-5);
    }

    if status == 0 {
        io.guard.devinit_progress().set(DevinitProgress::BusPending);
    }
    let bus = finish_gp104_bus(io.guard);
    if status == 0 && bus.is_ok() {
        io.guard.devinit_progress().set(DevinitProgress::Idle);
        Ok(())
    } else {
        Err(-5)
    }
}

fn finish_gp104_bus(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut mask = bus_stage::INTERRUPT_MASK_AT_CONSTRUCT;
    bus_stage::gp104_finish_devinit(
        &mut crate::adapter_start::McReset(guard),
        &mut mask,
        |location, address, detail| {
            // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
            unsafe {
                for value in [location, address, detail] {
                    nv_rs_bringup_note(pci, 0x4449_00d0, value);
                }
            }
        },
    )
    .map_err(|_| -5)
}

fn reconcile_gp104_bus(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    match guard.devinit_progress().get() {
        DevinitProgress::Fresh => {
            if !bus_stage::gp104_devinit_bus_ready(guard).map_err(|_| -5)? {
                finish_gp104_bus(guard)?;
            }
        }
        DevinitProgress::BusPending => finish_gp104_bus(guard)?,
        DevinitProgress::Idle => return Ok(()),
        _ => return Err(-5),
    }
    guard.devinit_progress().set(DevinitProgress::Idle);
    Ok(())
}

/// Captured VBIOS image backing (`BAR0 PROM` or `ACPI _ROM`) with exact valid byte length
/// and source tag so Devinit parsing applies NPDE rules strictly to ACPI captures while
/// keeping legacy PCIR-only translation for raw BAR0 PROM reads.
struct CapturedRom {
    buf: HeapBuf,
    len: usize,
    from_acpi: bool,
}

impl CapturedRom {
    fn as_slice(&self) -> &[u8] {
        &self.buf.as_slice()[..self.len]
    }

    fn from_acpi(&self) -> bool {
        self.from_acpi
    }
}

/// Reads `GV100_DEVINIT_PROM_BYTES` from BAR0 PROM (`0x300000`) starting from the
/// already-fetched first dword.
///
/// Payload dwords are intentionally NOT filtered for `u32::MAX` or `0xbad*`:
/// binary VBIOS payloads (x86 `0xba` opcodes, compressed UEFI GOP, signed HS
/// microcode, and erased `0xff` padding) legitimately contain both patterns
/// (matching `nv_rs_core::gpu::rom::PromSelection::capture` and the GV100 PROM
/// reader). BAR0/PRI aperture health is verified on fixed hardware registers
/// (`PMC_BOOT_0`, `PCI_COMMAND`), PCI transport errors propagate on every read,
/// and Devinit payload integrity is verified by `parse_devinit_from_rom` plus
/// PMU Falcon HS signature checks.
fn read_prom_image(
    first: u32,
    read_prom32: &mut impl FnMut(u32) -> Result<u32, i32>,
    alloc_buf: &mut impl FnMut(usize) -> Option<HeapBuf>,
) -> Result<CapturedRom, i32> {
    let mut buf = alloc_buf(GV100_DEVINIT_PROM_BYTES).ok_or(-12)?;
    let dst = buf.as_mut_slice();
    nv_rs_core::le::idx::put_u32(dst, 0, first);
    let mut index = 1usize;
    while index * 4 < dst.len() {
        let value = read_prom32(rom::PROM_BASE + (index as u32) * 4)?;
        nv_rs_core::le::idx::put_u32(dst, index * 4, value);
        index += 1;
    }
    Ok(CapturedRom {
        buf,
        len: GV100_DEVINIT_PROM_BYTES,
        from_acpi: false,
    })
}

#[inline(never)]
fn parse_devinit_for_source(
    bytes: &[u8],
    from_acpi: bool,
) -> Result<vbios_devinit::DevinitImage, vbios_devinit::Error> {
    if from_acpi {
        vbios_devinit::parse_devinit_from_acpi_rom(bytes)
    } else {
        vbios_devinit::parse_devinit_from_rom(bytes)
    }
}

#[inline(never)]
fn rom_has_devinit_payload(bytes: &[u8], from_acpi: bool) -> bool {
    parse_devinit_for_source(bytes, from_acpi)
        .is_ok_and(|img| vbios_devinit::devinit_packable(bytes, &img))
}

/// Captures the VBIOS image from BAR0 PROM (`0x300000`) when its first word carries a
/// PCI/NVIDIA expansion ROM signature (`0xaa55`, `0x4e56`, `0xbb77`), or falls back to
/// ACPI `_ROM` (`rom_acpi::CAPACITY`, 512 KiB) for Optimus mobile GPUs whose VBIOS is
/// not mapped in BAR0 PROM.
///
/// Steps the ACPI `_ROM` chunk size down (`4096 -> 2048 -> 1024 -> 512`) only on
/// `NvStatus(0xffff)` (`NV_ERR_GENERIC`, which stock `_nv049576rm` /
/// `nv_rs_rom_acpi_read` returns for short-read tails as well as `_ROM` evaluation
/// failures and malformed outputs) so complete non-4 KiB-aligned tails are captured
/// without truncation while every other `NvStatus` exits immediately without retry.
/// Declared PCI/NPDE image extents are validated via [`rom_validate::declared_extent`]
/// before accepting the capture (never treating `0xffff` alone as proof of EOF).
///
/// PCI transport errors (e.g. `-ENODEV` on removal) propagate immediately. If ACPI `_ROM`
/// is unavailable, incomplete, or passes structural validation without containing a
/// parseable Devinit image, falls back to BAR0 PROM whenever BAR0 word 0 is readable
/// non-zero data or the captured raw BAR0 PROM contains a parseable Devinit payload, so
/// both `NVGI`-prefixed and zero-prefixed raw PROM images remain usable by
/// `parse_devinit_from_rom`.
/// Returns `(rom, from_acpi)`.
fn capture_rom_prom_or_acpi_with_alloc(
    mut read_prom32: impl FnMut(u32) -> Result<u32, i32>,
    mut read_acpi_chunk: impl FnMut(u32, &mut [u8]) -> Result<(), AcpiRomReadError>,
    mut alloc_buf: impl FnMut(usize) -> Option<HeapBuf>,
) -> Result<(CapturedRom, bool), i32> {
    let first = read_prom32(rom::PROM_BASE)?;
    if rom_validate::is_image_signature(first & 0xffff) {
        return Ok((
            read_prom_image(first, &mut read_prom32, &mut alloc_buf)?,
            false,
        ));
    }
    let bar0_readable = first != 0 && first != u32::MAX && (first >> 20) != 0xbad;
    let mut acpi_oom = false;
    if let Some(mut buf) = alloc_buf(nv_rs_core::gpu::rom_acpi::CAPACITY) {
        let dst = buf.as_mut_slice();
        let mut off = 0usize;
        let mut step = 4096usize;
        while off < dst.len() && step >= 512 {
            let len = step.min(dst.len() - off);
            let off_u32 = u32::try_from(off).map_err(|_| -22)?;
            match read_acpi_chunk(off_u32, &mut dst[off..off + len]) {
                Ok(()) => {
                    off += len;
                    if !rom_validate::is_image_signature(u32::from(nv_rs_core::le::idx::u16(
                        dst, 0,
                    ))) {
                        break;
                    }
                    if let Some(extent) = rom_validate::declared_extent(&dst[..off]) {
                        if rom_has_devinit_payload(&dst[..extent], true) {
                            return Ok((
                                CapturedRom {
                                    buf,
                                    len: extent,
                                    from_acpi: true,
                                },
                                true,
                            ));
                        }
                        // Drop the payload-free 512 KiB ACPI buffer before attempting
                        // the 256 KiB BAR0 fallback allocation.
                        break;
                    }
                }
                Err(AcpiRomReadError::Transport(rc)) => return Err(rc),
                Err(AcpiRomReadError::Status(0xffff)) => step >>= 1,
                Err(AcpiRomReadError::Status(_)) => break,
            }
        }
    } else {
        acpi_oom = true;
    }
    let bar0 = read_prom_image(first, &mut read_prom32, &mut alloc_buf)?;
    if bar0_readable || rom_has_devinit_payload(bar0.as_slice(), false) {
        return Ok((bar0, false));
    }
    Err(if acpi_oom { -12 } else { -5 })
}

fn capture_rom_prom_or_acpi(
    read_prom32: impl FnMut(u32) -> Result<u32, i32>,
    read_acpi_chunk: impl FnMut(u32, &mut [u8]) -> Result<(), AcpiRomReadError>,
) -> Result<(CapturedRom, bool), i32> {
    capture_rom_prom_or_acpi_with_alloc(read_prom32, read_acpi_chunk, HeapBuf::alloc)
}

#[inline(never)]
fn capture_gp104_prom(guard: &mut LockedGpuRegisters) -> Result<CapturedRom, i32> {
    let pci = guard.pci_token();
    let (rom, from_acpi) = capture_rom_prom_or_acpi(
        |reg| guard.read(reg),
        |off, dst| {
            // SAFETY: `pci` is the live PCI token held by `guard`; `dst` is writable.
            unsafe { read_acpi_rom_chunk(pci, off, dst) }
        },
    )?;
    if !from_acpi {
        // Confirm BAR0/PRI health on fixed `PMC_BOOT_0` after the 256 KiB PROM copy
        // without falsely rejecting binary ROM payload words matching `0xbad*`/`u32::MAX`.
        let boot0 = guard.read(0x0)?;
        if boot0 == u32::MAX || boot0 >> 20 == 0xbad {
            return Err(-5);
        }
    }
    // SAFETY: diagnostic note on live PCI token held by `guard`.
    unsafe { nv_rs_bringup_note(pci, NOTE_ROM_SOURCE, if from_acpi { 2 } else { 1 }) };
    Ok(rom)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gp104FramebufferFacts {
    pub(crate) ram_type: u32,
    pub(crate) geometry: nv_rs_core::gpu::gp104_framebuffer::Gp104FramebufferGeometry,
}

#[cfg(not(nv_rs_edu_guest))]
fn gp104_framebuffer_facts_with<
    R: RegisterIo + nv_rs_core::gpu::gr_level::FuseDiagnostics,
>(
    rom: &[u8],
    io: &mut R,
) -> Result<Gp104FramebufferFacts, i32> {
    let ram_type = nv_rs_core::gpu::rom_bit::gp104_ram_type(rom, io).map_err(|_| -5)?;
    let geometry =
        nv_rs_core::gpu::gp104_framebuffer::Gp104FramebufferGeometry::read(io, ram_type)
            .map_err(|_| -5)?;
    Ok(Gp104FramebufferFacts { ram_type, geometry })
}

/// Reads GP104 VBIOS RAM type and physical framebuffer geometry while the PMU is stopped.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn gp104_framebuffer_facts(
    guard: &mut LockedGpuRegisters,
) -> Result<Gp104FramebufferFacts, i32> {
    let prom = capture_gp104_prom(guard)?;
    let mut io = DevinitIo {
        guard,
        monotonic_timeout: false,
        dma: None,
        image: None,
        vaspace_fb: None,
        pci: core::ptr::null_mut(),
    };
    gp104_framebuffer_facts_with(prom.as_slice(), &mut io)
}

/// The discrete GP104 first-open Devinit path verified on Tesla P4.
#[inline(never)]
fn gp104_cold_post(
    guard: &mut LockedGpuRegisters,
    firmware: &LoadedPack,
    prom: &CapturedRom,
    chip: PascalDevinitChip,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    // The Pascal startup path has already enabled bus mastering.
    let command = guard.read(PCI_COMMAND)?;
    if command == u32::MAX || command >> 20 == 0xbad || command & 4 == 0 {
        return Err(-5);
    }
    let pack = firmware.pack().map_err(|_| -22)?;
    let prom_bytes = prom.as_slice();
    let image = parse_devinit_for_source(prom_bytes, prom.from_acpi()).map_err(|_| -22)?;
    let mut code = HeapBuf::alloc(vbios_devinit::MAX_DEVINIT_DMA_BYTES).ok_or(-12)?;
    let mut data = HeapBuf::alloc(vbios_devinit::MAX_DEVINIT_DMA_BYTES).ok_or(-12)?;
    let packed = vbios_devinit::pack_devinit_buffers(
        prom_bytes,
        &image,
        code.as_mut_slice(),
        data.as_mut_slice(),
    )
    .map_err(|_| -22)?;
    let scratch_bytes = acr_unload::loader_scratch_bytes(&pack).map_err(|_| -22)?;
    let mut scratch = HeapBuf::alloc(scratch_bytes).ok_or(-12)?;
    let workspace = HeapBuf::alloc(mem::size_of::<Workspace>()).ok_or(-12)?;
    // SAFETY: `workspace` is a uniquely owned, heap-aligned, zero-initialized allocation of
    // `size_of::<Workspace>()` bytes (`Workspace` is valid all-zero and lives for the scope of this ref).
    let workspace = unsafe { &mut *workspace.ptr.as_ptr().cast::<Workspace>() };
    // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 2) };

    let code_bytes = code
        .as_slice()
        .get(..packed.code_buf_size as usize)
        .ok_or(-22)?;
    let data_bytes = data
        .as_slice()
        .get(..packed.data_buf_size as usize)
        .ok_or(-22)?;
    let track_recovery = matches!(chip, PascalDevinitChip::Gp104 | PascalDevinitChip::Gp106);
    match guard.with_gp104_cold_post_dma(track_recovery, |guard, dma| {
        let mut code_dma = None;
        let mut data_dma = None;
        let result = (|| {
            code_dma = Some(stage_devinit_dma(dma, code_bytes).map_err(|error| error.0)?);
            data_dma = Some(stage_devinit_dma(dma, data_bytes).map_err(|error| error.0)?);
            let descriptor = vbios_devinit::build_pmu_bl_desc(
                &packed,
                code_dma.as_ref().ok_or(-5)?.1.address,
                data_dma.as_ref().ok_or(-5)?.1.address,
            );
            run_gp104_devinit(
                guard,
                &pack,
                workspace,
                scratch.as_mut_slice(),
                &descriptor,
                chip,
            )
        })();
        if guard.devinit_progress().get() != DevinitProgress::DmaRetained {
            for (backing, mapping) in [data_dma, code_dma].into_iter().flatten() {
                if dma.unmap(&backing, &mapping).is_ok() {
                    let _ = dma.release(&backing);
                }
            }
        }
        result
    }) {
        crate::gpu::ColdPostDmaExit::Completed(result) => result,
        crate::gpu::ColdPostDmaExit::Precondition(err) => Err(err),
        crate::gpu::ColdPostDmaExit::Retained => {
            // SAFETY: `pci` is a live PCI token owned by `guard`; `nv_rs_bringup_note` copies immediate diagnostic words.
            unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 0x8000_0003) };
            Err(-5)
        }
    }
}

#[cfg(test)]
mod rom_capture_tests {
    #[test]
    fn prom_with_aa55_signature_reads_bar0_without_calling_acpi() {
        use super::{capture_rom_prom_or_acpi, rom, GV100_DEVINIT_PROM_BYTES};

        let mut acpi_calls = 0u32;
        let (captured, from_acpi) = capture_rom_prom_or_acpi(
            |reg| {
                let off = (reg - rom::PROM_BASE) as usize;
                Ok(if off == 0 {
                    0x0002_aa55
                } else {
                    0x1000_0000 | (off as u32)
                })
            },
            |_, _| {
                acpi_calls += 1;
                Err(crate::rom_acquire::AcpiRomReadError::Status(0x56))
            },
        )
        .expect("PROM path must succeed");
        assert!(!from_acpi);
        assert_eq!(acpi_calls, 0);
        assert_eq!(captured.as_slice().len(), GV100_DEVINIT_PROM_BYTES);
        assert_eq!(&captured.as_slice()[..4], &[0x55, 0xaa, 0x02, 0x00]);
        assert_eq!(
            u32::from_le_bytes(captured.as_slice()[4..8].try_into().unwrap()),
            0x1000_0004
        );
    }

    pub(super) fn write_pci_rom_header(
        rom: &mut [u8],
        off: usize,
        blocks: u16,
        code_type: u8,
        last: bool,
    ) {
        rom[off..off + 2].copy_from_slice(&0xaa55u16.to_le_bytes());
        rom[off + 0x18..off + 0x1a].copy_from_slice(&0x0040u16.to_le_bytes());
        let pcir = off + 0x40;
        rom[pcir..pcir + 4].copy_from_slice(b"PCIR");
        rom[pcir + 0x0a..pcir + 0x0c].copy_from_slice(&0x0018u16.to_le_bytes());
        rom[pcir + 0x10..pcir + 0x12].copy_from_slice(&blocks.to_le_bytes());
        rom[pcir + 0x14] = code_type;
        rom[pcir + 0x15] = if last { 0x80 } else { 0x00 };
    }

    fn write_npde_header(rom: &mut [u8], off: usize, stride_blocks: u16, last: bool) {
        rom[off..off + 4].copy_from_slice(b"NPDE");
        rom[off + 4..off + 6].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[off + 6..off + 8].copy_from_slice(&0x000cu16.to_le_bytes());
        rom[off + 8..off + 10].copy_from_slice(&stride_blocks.to_le_bytes());
        rom[off + 10] = if last { 0x80 } else { 0x00 };
    }

    fn build_non_4k_multi_image_rom_with_uefi_pcir(
        uefi_pcir_blocks: u16,
        fill_pattern: bool,
    ) -> std::vec::Vec<u8> {
        // 10 KiB + 512 B = 10,752 bytes (21 * 512 B):
        // Image 0 (x86, 4096 B) -> Image 1 (UEFI, NPDE stride 4096 B, continues) -> Image 2 (NVFW, 2560 B).
        let mut rom = std::vec![0u8; 4096 * 2 + 2048 + 512];
        if fill_pattern {
            for (i, b) in rom.iter_mut().enumerate() {
                *b = ((i * 31) ^ 0x5a) as u8;
            }
        }
        write_pci_rom_header(&mut rom, 0, 8, 0x00, false);
        write_pci_rom_header(&mut rom, 4096, uefi_pcir_blocks, 0x03, true);
        // NPDE at 4096 + 0x60 overrides PCIR stride/last so Image 2 starts at physical 0x2000.
        write_npde_header(&mut rom, 4096 + 0x60, 8, false);
        write_pci_rom_header(&mut rom, 8192, 5, 0xe0, true);
        write_minimal_devinit_payload(&mut rom, 0x100, 0x1100, 0x2100);
        rom
    }

    fn build_non_4k_multi_image_rom() -> std::vec::Vec<u8> {
        build_non_4k_multi_image_rom_with_uefi_pcir(8, true)
    }

    fn read_acpi_slice(
        rom: &[u8],
        cutoff: usize,
        off: u32,
        dst: &mut [u8],
    ) -> Result<(), crate::rom_acquire::AcpiRomReadError> {
        let start = off as usize;
        let end = start + dst.len();
        if end > cutoff.min(rom.len()) {
            return Err(crate::rom_acquire::AcpiRomReadError::Status(0xffff));
        }
        dst.copy_from_slice(&rom[start..end]);
        Ok(())
    }

    fn read_bar0_word(bar0: &[u8], reg: u32) -> Result<u32, i32> {
        let off = (reg - super::rom::PROM_BASE) as usize;
        Ok(u32::from_le_bytes(bar0[off..off + 4].try_into().unwrap()))
    }

    #[test]
    fn prom_without_signature_falls_back_to_acpi_and_steps_down_non_4k_tail() {
        use super::capture_rom_prom_or_acpi;

        let fake_rom = build_non_4k_multi_image_rom();
        let mut req_sizes = std::vec::Vec::new();
        let (captured, from_acpi) = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| {
                req_sizes.push(dst.len());
                read_acpi_slice(&fake_rom, fake_rom.len(), off, dst)
            },
        )
        .expect("ACPI _ROM fallback must capture full non-4K-aligned image");
        assert!(from_acpi);
        assert_eq!(captured.as_slice(), fake_rom.as_slice());
        // After two 4096-byte reads (8192), 4096 fails EOF -> 2048 succeeds (10240) ->
        // 2048/1024 fail -> 512 succeeds (10752) -> declared extent matches and returns.
        assert_eq!(req_sizes, [4096, 4096, 4096, 2048, 2048, 1024, 512]);
    }

    #[test]
    fn acpi_truncated_prefix_after_0xffff_is_rejected() {
        use super::capture_rom_prom_or_acpi;

        let fake_rom = build_non_4k_multi_image_rom();
        for cutoff in [4096usize, 8192, 10240] {
            let err = capture_rom_prom_or_acpi(
                |_| Ok(0),
                |off, dst| read_acpi_slice(&fake_rom, cutoff, off, dst),
            );
            assert_eq!(
                err.err(),
                Some(-5),
                "truncated ACPI _ROM prefix at {cutoff} bytes must be rejected"
            );
        }
    }

    #[test]
    fn headerless_readable_bar0_prom_falls_back_when_acpi_unavailable_or_truncated() {
        use super::{capture_rom_prom_or_acpi, rom, GV100_DEVINIT_PROM_BYTES};
        use crate::rom_acquire::AcpiRomReadError;

        let fake_rom = build_non_4k_multi_image_rom();
        // Readable non-zero headerless BAR0 PROM (e.g. NVGI or raw BIT image) falls back
        // to BAR0 when ACPI is unsupported (`0x56`) or truncated (`0xffff` after 4 KiB).
        for acpi_truncated in [false, true] {
            let (captured, from_acpi) = capture_rom_prom_or_acpi(
                |reg| {
                    let off = (reg - rom::PROM_BASE) as usize;
                    Ok(if off == 0 {
                        0x4947_564e // "NVGI" (non-zero, non-aa55, non-bad)
                    } else {
                        0x2000_0000 | (off as u32)
                    })
                },
                |off, dst| {
                    if !acpi_truncated {
                        return Err(AcpiRomReadError::Status(0x56));
                    }
                    read_acpi_slice(&fake_rom, 4096, off, dst)
                },
            )
            .expect("readable headerless BAR0 PROM must remain usable when ACPI fails");
            assert!(!from_acpi);
            assert_eq!(captured.as_slice().len(), GV100_DEVINIT_PROM_BYTES);
            assert_eq!(&captured.as_slice()[..4], b"NVGI");
        }

        // PCI transport failure (`-ENODEV`) must still propagate instead of reading BAR0.
        let transport_err = capture_rom_prom_or_acpi(
            |_| Ok(0x4947_564e),
            |_, _| Err(AcpiRomReadError::Transport(-19)),
        );
        assert_eq!(transport_err.err(), Some(-19));
    }

    #[test]
    fn acpi_buffer_alloc_failure_preserves_headerless_bar0_fallback() {
        use super::{
            capture_rom_prom_or_acpi_with_alloc, rom, HeapBuf, GV100_DEVINIT_PROM_BYTES,
        };
        use crate::rom_acquire::AcpiRomReadError;

        let mut acpi_calls = 0u32;
        let (captured, from_acpi) = capture_rom_prom_or_acpi_with_alloc(
            |reg| {
                let off = (reg - rom::PROM_BASE) as usize;
                Ok(if off == 0 {
                    0x4947_564e // "NVGI" headerless readable BAR0 PROM
                } else {
                    0x3000_0000 | (off as u32)
                })
            },
            |_, _| {
                acpi_calls += 1;
                Err(AcpiRomReadError::Status(0x56))
            },
            |bytes| {
                if bytes > GV100_DEVINIT_PROM_BYTES {
                    None
                } else {
                    HeapBuf::alloc(bytes)
                }
            },
        )
        .expect("512 KiB ACPI buffer OOM must fall back to 256 KiB headerless BAR0 PROM");
        assert!(!from_acpi);
        assert_eq!(acpi_calls, 0);
        assert_eq!(captured.as_slice().len(), GV100_DEVINIT_PROM_BYTES);
        assert_eq!(&captured.as_slice()[..4], b"NVGI");

        // When BAR0 is unreadable/unmapped and the 512 KiB ACPI buffer fails to allocate,
        // preserve `-ENOMEM` (`-12`) instead of masking it as `-EIO`.
        for unreadable_first in [0u32, u32::MAX, 0xbadf_1000] {
            let err = capture_rom_prom_or_acpi_with_alloc(
                |_| Ok(unreadable_first),
                |_, _| Ok(()),
                |_| None,
            );
            assert_eq!(err.err(), Some(-12));
        }

        // If both the 512 KiB ACPI allocation and the 256 KiB BAR0 allocation fail, return `-12`.
        let both_oom =
            capture_rom_prom_or_acpi_with_alloc(|_| Ok(0x4947_564e), |_, _| Ok(()), |_| None);
        assert_eq!(both_oom.err(), Some(-12));
    }

    #[test]
    fn acpi_transport_error_and_non_eof_status_fail_instead_of_truncating() {
        use super::capture_rom_prom_or_acpi;
        use crate::rom_acquire::AcpiRomReadError;

        let fake_rom = build_non_4k_multi_image_rom();
        // PCI removal (`-19` / `-ENODEV`) after first chunk must propagate, never return truncated ROM.
        let err = capture_rom_prom_or_acpi(
            |_| Ok(0xffff_ffff),
            |off, dst| {
                if off == 0 {
                    dst.copy_from_slice(&fake_rom[..dst.len()]);
                    Ok(())
                } else {
                    Err(AcpiRomReadError::Transport(-19))
                }
            },
        );
        assert_eq!(err.err(), Some(-19));

        // Non-0xffff statuses (`0x1f`, `0x3d`, `0x56`, or any other unexpected NvStatus)
        // exit immediately on the first error without halving `step` or retrying.
        for status in [0x1fu32, 0x3d, 0x56, 0x25] {
            let mut calls = 0u32;
            let err_status = capture_rom_prom_or_acpi(
                |_| Ok(0xbadf_1000),
                |off, dst| {
                    calls += 1;
                    if off == 0 {
                        dst.copy_from_slice(&fake_rom[..dst.len()]);
                        Ok(())
                    } else {
                        Err(AcpiRomReadError::Status(status))
                    }
                },
            );
            assert_eq!(err_status.err(), Some(-5));
            assert_eq!(calls, 2, "status {status:#x} must not retry or halve step");
        }

        // Immediate ACPI `_ROM` evaluation failure (`0xffff` at offset 0) is bounded to
        // four halvings (`4096 -> 2048 -> 1024 -> 512`) and returns `-5` on unmapped BAR0.
        let mut eval_fail_sizes = std::vec::Vec::new();
        let eval_fail = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |_, dst| {
                eval_fail_sizes.push(dst.len());
                Err(AcpiRomReadError::Status(0xffff))
            },
        );
        assert_eq!(eval_fail.err(), Some(-5));
        assert_eq!(eval_fail_sizes, [4096, 2048, 1024, 512]);
    }

    #[test]
    fn missing_signature_and_prom_read_errors_fail_cleanly() {
        use super::capture_rom_prom_or_acpi;
        use crate::rom_acquire::AcpiRomReadError;

        // BAR0 read error propagates immediately without touching ACPI _ROM.
        let mut acpi_calls = 0u32;
        let prom_err = capture_rom_prom_or_acpi(
            |_| Err(-19),
            |_, _| {
                acpi_calls += 1;
                Ok(())
            },
        );
        assert_eq!(prom_err.err(), Some(-19));
        assert_eq!(acpi_calls, 0);

        // Missing `0xaa55` signature in both BAR0 PROM and ACPI `_ROM` fails with `-5`.
        let no_sig = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| {
                if off == 0 {
                    dst.fill(0);
                    Ok(())
                } else {
                    Err(AcpiRomReadError::Status(0xffff))
                }
            },
        );
        assert_eq!(no_sig.err(), Some(-5));
    }

    #[test]
    fn prom_capture_preserves_binary_payload_words_matching_bad_or_erased_patterns() {
        use super::{capture_rom_prom_or_acpi, rom};
        use crate::rom_acquire::AcpiRomReadError;

        // Real 256 KiB VBIOS images routinely contain `0xbad*` (e.g. x86 `0xba` opcodes,
        // compressed UEFI, signed HS code) and `0xffff_ffff` (erased flash padding).
        for first_word in [0x0002_aa55u32, 0x4947_564eu32] {
            let (captured, from_acpi) = capture_rom_prom_or_acpi(
                |reg| {
                    let off = (reg - rom::PROM_BASE) as usize;
                    Ok(match off {
                        0 => first_word,
                        4 => 0xbad0_1234,
                        8 => 0xffff_ffff,
                        _ => 0x1234_5678,
                    })
                },
                |_, _| Err(AcpiRomReadError::Status(0x56)),
            )
            .expect("binary ROM payload words must not be rejected as PRI faults");
            assert!(!from_acpi);
            assert_eq!(
                u32::from_le_bytes(captured.as_slice()[4..8].try_into().unwrap()),
                0xbad0_1234
            );
            assert_eq!(
                u32::from_le_bytes(captured.as_slice()[8..12].try_into().unwrap()),
                0xffff_ffff
            );
        }
    }

    pub(super) fn write_minimal_devinit_payload(
        rom: &mut [u8],
        bit_off: usize,
        tbl_logical: u32,
        tbl_phys: usize,
    ) {
        // BIT header + Falcon Data token pointing to `tbl_logical`.
        rom[bit_off..bit_off + 0x40].fill(0);
        rom[tbl_phys..tbl_phys + 0x380].fill(0);
        let ptr_off = bit_off + 0x20;
        rom[bit_off..bit_off + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit_off + 8] = 12; // hdr_sz
        rom[bit_off + 9] = 6; // tok_sz
        rom[bit_off + 10] = 1; // tok_cnt
        rom[bit_off + 12] = 0x70; // Falcon Data token
        rom[bit_off + 13] = 2; // dver
        rom[bit_off + 14..bit_off + 16].copy_from_slice(&4u16.to_le_bytes());
        rom[bit_off + 16..bit_off + 18].copy_from_slice(&(ptr_off as u16).to_le_bytes());
        rom[ptr_off..ptr_off + 4].copy_from_slice(&tbl_logical.to_le_bytes());

        // PMU lookup table at `tbl_phys` -> Devinit descriptor at `tbl_logical + 0x100` (`tbl_phys + 0x100`).
        let desc_logical = tbl_logical + 0x100;
        let desc_phys = tbl_phys + 0x100;
        rom[tbl_phys] = 1; // tbl_ver
        rom[tbl_phys + 1] = 6; // tbl_hs
        rom[tbl_phys + 2] = 6; // tbl_es
        rom[tbl_phys + 3] = 1; // tbl_ec
        rom[tbl_phys + 6] = 4; // app_id = Devinit
        rom[tbl_phys + 7] = 1; // tgt_id = PMU
        rom[tbl_phys + 8..tbl_phys + 12].copy_from_slice(&desc_logical.to_le_bytes());

        // FALCON_UCODE_DESC_V1 at `desc_phys` (`ucode_rom_offset = desc_phys + 0x30`, DMEM at `+0xb0`).
        // Contiguous DMEM layout (`dmem_phys_base=0`, `dmem_load_size=0x80`, `tables=0x80..0xc0`,
        // `scripts=0xc0..0x100`) so the packed payload fits within the 0x100-byte DMA upload prefix.
        rom[desc_phys..desc_phys + 4].copy_from_slice(&0x0100u32.to_le_bytes()); // stored_sz
        rom[desc_phys + 0x0c..desc_phys + 0x10].copy_from_slice(&0x0000u32.to_le_bytes()); // interface_off
        rom[desc_phys + 0x14..desc_phys + 0x18].copy_from_slice(&0x0080u32.to_le_bytes()); // imem_load_size
        rom[desc_phys + 0x24..desc_phys + 0x28].copy_from_slice(&0x0080u32.to_le_bytes()); // dmem_offset
        rom[desc_phys + 0x28..desc_phys + 0x2c].copy_from_slice(&0x0000u32.to_le_bytes()); // dmem_phys_base
        rom[desc_phys + 0x2c..desc_phys + 0x30].copy_from_slice(&0x0080u32.to_le_bytes()); // dmem_load_size

        // App Interface Table at `desc_phys + 0xb0` -> Devinit Interface at DMEM 0x20 (`desc_phys + 0xd0`).
        let app = desc_phys + 0xb0;
        let di = desc_phys + 0xd0;
        rom[app] = 1;
        rom[app + 1] = 4;
        rom[app + 2] = 8;
        rom[app + 3] = 1;
        rom[app + 4..app + 8].copy_from_slice(&1u32.to_le_bytes()); // aid = 1
        rom[app + 8..app + 12].copy_from_slice(&0x0020u32.to_le_bytes()); // aoff
        rom[di..di + 2].copy_from_slice(&1u16.to_le_bytes()); // version = 1
        rom[di + 0x08..di + 0x0c].copy_from_slice(&0x0080u32.to_le_bytes()); // tables_dmem_off
        rom[di + 0x0c..di + 0x10].copy_from_slice(&(tbl_logical + 0x300).to_le_bytes());
        rom[di + 0x10..di + 0x14].copy_from_slice(&0x00c0u32.to_le_bytes()); // scripts_dmem_off
        rom[di + 0x14..di + 0x18].copy_from_slice(&(tbl_logical + 0x340).to_le_bytes());
        rom[di + 0x1c..di + 0x1e].copy_from_slice(&0x0040u16.to_le_bytes()); // scripts_size
    }

    #[test]
    fn acpi_multi_image_npde_rom_parses_end_to_end_with_vbios_devinit() {
        use super::{capture_rom_prom_or_acpi, vbios_devinit};

        // Multi-image VBIOS where Image 1 (UEFI) has PCIR blocks=6, last=1 overridden by
        // NPDE stride=8, last=0 so Image 2 (NVFW, non-4K tail) starts at physical 0x2000.
        let rom = build_non_4k_multi_image_rom_with_uefi_pcir(6, false);

        let (captured, from_acpi) = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&rom, rom.len(), off, dst),
        )
        .expect("multi-image NPDE ACPI _ROM capture must succeed");
        assert!(from_acpi);
        assert!(captured.from_acpi());
        let parsed = vbios_devinit::parse_devinit_from_acpi_rom(captured.as_slice()).expect(
            "captured NPDE multi-image ACPI ROM must parse with parse_devinit_from_acpi_rom",
        );
        assert_eq!(parsed.ucode_rom_offset, 0x2230);
        assert_eq!(parsed.tables_rom_off, 0x2400);
        assert_eq!(parsed.scripts_rom_off, 0x2440);
        assert_eq!(parsed.tables_size, 0x40);
        assert_eq!(parsed.scripts_size, 0x40);
        // Raw BAR0 parser (`parse_devinit_from_rom`) keeps legacy PCIR-only stride (`3072`),
        // so it must not apply NPDE (`4096`) to existing raw BAR0 captures.
        assert!(vbios_devinit::parse_devinit_from_rom(captured.as_slice()).is_err());

        // `x86 -> NVFW (0xe0) -> UEFI (0x03)`: trailing UEFI image must NOT advance logical
        // offsets pointing into NVFW, on either BAR0 or ACPI capture/parse paths.
        let mut trailing_uefi_rom = std::vec![0u8; 4096 * 3];
        write_pci_rom_header(&mut trailing_uefi_rom, 0, 8, 0x00, false);
        write_pci_rom_header(&mut trailing_uefi_rom, 4096, 8, 0xe0, false);
        write_pci_rom_header(&mut trailing_uefi_rom, 8192, 8, 0x03, true);
        write_minimal_devinit_payload(&mut trailing_uefi_rom, 0x100, 0x1100, 0x1100);
        let (cap_acpi_trail, from_acpi_trail) = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&trailing_uefi_rom, trailing_uefi_rom.len(), off, dst),
        )
        .expect("x86 -> NVFW -> UEFI ACPI _ROM capture must succeed");
        assert!(from_acpi_trail);
        let parsed_acpi_trail =
            vbios_devinit::parse_devinit_from_acpi_rom(cap_acpi_trail.as_slice())
                .expect("x86 -> NVFW -> UEFI ACPI ROM must parse NVFW offsets");
        assert_eq!(parsed_acpi_trail.ucode_rom_offset, 0x1230);
        assert_eq!(parsed_acpi_trail.tables_rom_off, 0x1400);
        assert_eq!(parsed_acpi_trail.scripts_rom_off, 0x1440);
        let mut bar0_trail = std::vec![0u8; super::GV100_DEVINIT_PROM_BYTES];
        bar0_trail[..trailing_uefi_rom.len()].copy_from_slice(&trailing_uefi_rom);
        let (cap_bar0_trail, from_acpi_bar0_trail) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0_trail, reg),
            |_, _| unreachable!("valid aa55 BAR0 must not query ACPI"),
        )
        .expect("x86 -> NVFW -> UEFI BAR0 capture must succeed");
        assert!(!from_acpi_bar0_trail);
        let parsed_bar0_trail = vbios_devinit::parse_devinit_from_rom(cap_bar0_trail.as_slice())
            .expect("x86 -> NVFW -> UEFI BAR0 ROM must parse NVFW offsets");
        assert_eq!(parsed_bar0_trail.ucode_rom_offset, 0x1230);
        assert_eq!(parsed_bar0_trail.tables_rom_off, 0x1400);
        assert_eq!(parsed_bar0_trail.scripts_rom_off, 0x1440);

        // Descriptors without secure code (`imem_sec_size == 0`, `imem_phys_base == 0`,
        // `imem_virt_base == 0x100`, `imem_sec_base == 0`) must remain accepted and packable
        // on both BAR0 and ACPI paths.
        let mut no_sec_rom = std::vec![0u8; 4096];
        write_pci_rom_header(&mut no_sec_rom, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut no_sec_rom, 0x100, 0x0900, 0x0900);
        let desc_phys = 0x0900 + 0x100;
        no_sec_rom[desc_phys + 0x18..desc_phys + 0x1c]
            .copy_from_slice(&0x0100u32.to_le_bytes()); // imem_virt_base = 0x100
        let mut code_buf = std::vec![0u8; vbios_devinit::MAX_DEVINIT_DMA_BYTES];
        let mut data_buf = std::vec![0u8; vbios_devinit::MAX_DEVINIT_DMA_BYTES];
        let (cap_acpi_nosec, from_acpi_nosec) = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&no_sec_rom, no_sec_rom.len(), off, dst),
        )
        .expect("zero-length secure segment ACPI capture must succeed");
        assert!(from_acpi_nosec);
        let parsed_acpi_nosec =
            vbios_devinit::parse_devinit_from_acpi_rom(cap_acpi_nosec.as_slice()).unwrap();
        let packed_acpi_nosec = vbios_devinit::pack_devinit_buffers(
            cap_acpi_nosec.as_slice(),
            &parsed_acpi_nosec,
            &mut code_buf,
            &mut data_buf,
        )
        .unwrap();
        assert_eq!((packed_acpi_nosec.sec_code_off, packed_acpi_nosec.sec_code_size), (0, 0));

        let mut bar0_nosec = std::vec![0u8; super::GV100_DEVINIT_PROM_BYTES];
        bar0_nosec[..no_sec_rom.len()].copy_from_slice(&no_sec_rom);
        let (cap_bar0_nosec, from_acpi_bar0_nosec) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0_nosec, reg),
            |_, _| unreachable!("valid aa55 BAR0 must not query ACPI"),
        )
        .expect("zero-length secure segment BAR0 capture must succeed");
        assert!(!from_acpi_bar0_nosec);
        let parsed_bar0_nosec =
            vbios_devinit::parse_devinit_from_rom(cap_bar0_nosec.as_slice()).unwrap();
        let packed_bar0_nosec = vbios_devinit::pack_devinit_buffers(
            cap_bar0_nosec.as_slice(),
            &parsed_bar0_nosec,
            &mut code_buf,
            &mut data_buf,
        )
        .unwrap();
        assert_eq!((packed_bar0_nosec.sec_code_off, packed_bar0_nosec.sec_code_size), (0, 0));

        // Empty code DMA upload (`imem_load_size == 0`) in ACPI must be rejected so usable
        // BAR0 fallback wins instead of failing later in `stage_devinit_dma` with `-EINVAL`.
        let mut empty_code_acpi = std::vec![0u8; 4096];
        write_pci_rom_header(&mut empty_code_acpi, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut empty_code_acpi, 0x100, 0x0900, 0x0900);
        empty_code_acpi[desc_phys + 0x14..desc_phys + 0x18]
            .copy_from_slice(&0u32.to_le_bytes()); // imem_load_size = 0
        let mut nvgi_bar0 = std::vec![0u8; super::GV100_DEVINIT_PROM_BYTES];
        nvgi_bar0[0..4].copy_from_slice(b"NVGI");
        write_minimal_devinit_payload(&mut nvgi_bar0, 0x100, 0x0500, 0x0500);
        let (fallback_empty, from_acpi_empty) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&nvgi_bar0, reg),
            |off, dst| read_acpi_slice(&empty_code_acpi, empty_code_acpi.len(), off, dst),
        )
        .expect("empty-code ACPI candidate must fall back to usable BAR0 PROM");
        assert!(!from_acpi_empty);
        assert_eq!(&fallback_empty.as_slice()[..4], b"NVGI");
    }

    #[test]
    fn headerless_bar0_fallback_preserved_when_acpi_lacks_devinit_payload() {
        use super::{capture_rom_prom_or_acpi, vbios_devinit, GV100_DEVINIT_PROM_BYTES};

        // Usable NVGI-prefixed BAR0 PROM with a valid Devinit BIT payload.
        let mut bar0 = std::vec![0u8; GV100_DEVINIT_PROM_BYTES];
        bar0[0..4].copy_from_slice(b"NVGI");
        write_minimal_devinit_payload(&mut bar0, 0x100, 0x0500, 0x0500);

        // ACPI image has a structurally valid terminal PCIR header, but NO BIT / Devinit token.
        let mut acpi_no_bit = std::vec![0u8; 4096];
        write_pci_rom_header(&mut acpi_no_bit, 0, 1, 0x00, true);

        let (captured, from_acpi) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_no_bit, acpi_no_bit.len(), off, dst),
        )
        .expect("must fall back to usable NVGI BAR0 when ACPI lacks Devinit firmware");
        assert!(!from_acpi);
        assert!(!captured.from_acpi());
        assert_eq!(&captured.as_slice()[..4], b"NVGI");
        let parsed_bar0 = vbios_devinit::parse_devinit_from_rom(captured.as_slice())
            .expect("BAR0 fallback image must parse Devinit cleanly");
        assert_eq!(parsed_bar0.ucode_rom_offset, 0x0630);

        // Conversely, when ACPI carries both a valid terminal PCIR chain AND a valid Devinit
        // payload, ACPI is selected cleanly.
        let mut acpi_with_bit = std::vec![0u8; 4096];
        write_pci_rom_header(&mut acpi_with_bit, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut acpi_with_bit, 0x100, 0x0900, 0x0900);
        let (captured_acpi, from_acpi2) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_with_bit, acpi_with_bit.len(), off, dst),
        )
        .expect("valid Devinit-bearing ACPI image must be selected");
        assert!(from_acpi2);
        assert!(captured_acpi.from_acpi());
        let parsed_acpi = vbios_devinit::parse_devinit_from_acpi_rom(captured_acpi.as_slice())
            .expect("selected ACPI image must parse Devinit cleanly");
        assert_eq!(parsed_acpi.ucode_rom_offset, 0x0a30);

        // When ACPI has no Devinit payload and BAR0 is unmapped (all zeros), capture must
        // reject with `-5` rather than returning the unusable ACPI image.
        let no_devinit_err = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&acpi_no_bit, acpi_no_bit.len(), off, dst),
        );
        assert_eq!(no_devinit_err.err(), Some(-5));

        // If the 256 KiB BAR0 fallback allocation fails after rejecting a payload-free ACPI
        // image, preserve `-12` (`-ENOMEM`) instead of returning the unusable ACPI bytes.
        let bar0_oom = super::capture_rom_prom_or_acpi_with_alloc(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_no_bit, acpi_no_bit.len(), off, dst),
            |bytes| {
                if bytes == GV100_DEVINIT_PROM_BYTES {
                    None
                } else {
                    super::HeapBuf::alloc(bytes)
                }
            },
        );
        assert_eq!(bar0_oom.err(), Some(-12));

        // An ACPI image whose parsed Devinit descriptor exceeds `MAX_DEVINIT_DMA_BYTES`
        // (`OversizedImage` in `pack_devinit_buffers`) must also be rejected in favor of
        // a usable BAR0 fallback (and fail with `-5` when BAR0 is unmapped).
        let mut acpi_oversized = std::vec![0u8; 0x1_2000]; // 72 KiB (144 * 512 B)
        write_pci_rom_header(&mut acpi_oversized, 0, 144, 0x00, true);
        write_minimal_devinit_payload(&mut acpi_oversized, 0x100, 0x0900, 0x0900);
        let desc_phys = 0x0900 + 0x100;
        acpi_oversized[desc_phys + 0x14..desc_phys + 0x18]
            .copy_from_slice(&0x0001_0000u32.to_le_bytes()); // imem_load_size == 64 KiB
        let parsed_ov = vbios_devinit::parse_devinit_from_acpi_rom(&acpi_oversized)
            .expect("parser alone accepts 64 KiB IMEM inside a 72 KiB ROM");
        assert!(!vbios_devinit::devinit_packable(&acpi_oversized, &parsed_ov));
        let (fallback_oversized, from_acpi_ov) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_oversized, acpi_oversized.len(), off, dst),
        )
        .expect("oversized ACPI Devinit payload must fall back to usable BAR0 PROM");
        assert!(!from_acpi_ov);
        assert_eq!(&fallback_oversized.as_slice()[..4], b"NVGI");
        let unmapped_oversized = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&acpi_oversized, acpi_oversized.len(), off, dst),
        );
        assert_eq!(unmapped_oversized.err(), Some(-5));

        // An ACPI layout whose packed DMEM/tables/scripts extend beyond the `data_sz` DMA
        // upload prefix (e.g. `dmem_phys_base=0x100` while `data_sz=0x100`) must be rejected
        // by `devinit_packable` so usable BAR0 fallback wins.
        let mut acpi_past_upload = std::vec![0u8; 4096];
        write_pci_rom_header(&mut acpi_past_upload, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut acpi_past_upload, 0x100, 0x0900, 0x0900);
        acpi_past_upload[desc_phys + 0x0c..desc_phys + 0x10]
            .copy_from_slice(&0x0100u32.to_le_bytes()); // interface_off
        acpi_past_upload[desc_phys + 0x28..desc_phys + 0x2c]
            .copy_from_slice(&0x0100u32.to_le_bytes()); // dmem_phys_base
        acpi_past_upload[desc_phys + 0xb0 + 8..desc_phys + 0xb0 + 12]
            .copy_from_slice(&0x0120u32.to_le_bytes()); // aoff
        acpi_past_upload[desc_phys + 0xd0 + 0x08..desc_phys + 0xd0 + 0x0c]
            .copy_from_slice(&0x0200u32.to_le_bytes()); // tables_dmem_off
        acpi_past_upload[desc_phys + 0xd0 + 0x10..desc_phys + 0xd0 + 0x14]
            .copy_from_slice(&0x0240u32.to_le_bytes()); // scripts_dmem_off
        let parsed_past = vbios_devinit::parse_devinit_from_acpi_rom(&acpi_past_upload)
            .expect("parser alone accepts non-contiguous DMEM offsets");
        assert!(!vbios_devinit::devinit_packable(&acpi_past_upload, &parsed_past));
        let (fallback_past, from_acpi_past) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_past_upload, acpi_past_upload.len(), off, dst),
        )
        .expect("ACPI layout extending past DMA upload prefix must fall back to BAR0");
        assert!(!from_acpi_past);
        assert_eq!(&fallback_past.as_slice()[..4], b"NVGI");

        // An ACPI candidate with overlapping DMEM/tables/scripts destinations (all at 0)
        // must be rejected so it cannot suppress a usable BAR0 fallback.
        let mut acpi_overlap_dmem = std::vec![0u8; 4096];
        write_pci_rom_header(&mut acpi_overlap_dmem, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut acpi_overlap_dmem, 0x100, 0x0900, 0x0900);
        acpi_overlap_dmem[desc_phys + 0xd0 + 0x08..desc_phys + 0xd0 + 0x0c]
            .copy_from_slice(&0x0000u32.to_le_bytes()); // tables_dmem_off = 0 (overlaps DMEM)
        acpi_overlap_dmem[desc_phys + 0xd0 + 0x10..desc_phys + 0xd0 + 0x14]
            .copy_from_slice(&0x0000u32.to_le_bytes()); // scripts_dmem_off = 0 (overlaps DMEM/tables)
        let parsed_ov_dmem = vbios_devinit::parse_devinit_from_acpi_rom(&acpi_overlap_dmem)
            .expect("parser alone accepts overlapping DMEM/tables/scripts offsets");
        assert!(!vbios_devinit::devinit_packable(
            &acpi_overlap_dmem,
            &parsed_ov_dmem
        ));
        let (fallback_ov_dmem, from_acpi_ov_dmem) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_overlap_dmem, acpi_overlap_dmem.len(), off, dst),
        )
        .expect("ACPI image with overlapping DMEM/tables/scripts must fall back to BAR0");
        assert!(!from_acpi_ov_dmem);
        assert_eq!(&fallback_ov_dmem.as_slice()[..4], b"NVGI");
        let unmapped_ov_dmem = capture_rom_prom_or_acpi(
            |_| Ok(0),
            |off, dst| read_acpi_slice(&acpi_overlap_dmem, acpi_overlap_dmem.len(), off, dst),
        );
        assert_eq!(unmapped_ov_dmem.err(), Some(-5));

        // Inconsistent secure-code metadata (`imem_sec_size > imem_load_size`) must be
        // rejected as `BadUcodeDesc` by both `pack_devinit_buffers` and `devinit_packable`.
        let mut acpi_bad_sec = std::vec![0u8; 4096];
        write_pci_rom_header(&mut acpi_bad_sec, 0, 8, 0x00, true);
        write_minimal_devinit_payload(&mut acpi_bad_sec, 0x100, 0x0900, 0x0900);
        acpi_bad_sec[desc_phys + 0x20..desc_phys + 0x24]
            .copy_from_slice(&0x0100u32.to_le_bytes()); // imem_sec_size (0x100) > imem_load_size (0x80)
        let parsed_bad_sec = vbios_devinit::parse_devinit_from_acpi_rom(&acpi_bad_sec)
            .expect("parser alone does not check imem_sec_size <= imem_load_size");
        assert!(!vbios_devinit::devinit_packable(&acpi_bad_sec, &parsed_bad_sec));
        let mut code_scratch = std::vec![0u8; vbios_devinit::MAX_DEVINIT_DMA_BYTES];
        let mut data_scratch = std::vec![0u8; vbios_devinit::MAX_DEVINIT_DMA_BYTES];
        assert!(vbios_devinit::pack_devinit_buffers(
            &acpi_bad_sec,
            &parsed_bad_sec,
            &mut code_scratch,
            &mut data_scratch,
        )
        .is_err());
        let (fallback_sec, from_acpi_sec) = capture_rom_prom_or_acpi(
            |reg| read_bar0_word(&bar0, reg),
            |off, dst| read_acpi_slice(&acpi_bad_sec, acpi_bad_sec.len(), off, dst),
        )
        .expect("ACPI image with inconsistent imem_sec_size must fall back to BAR0");
        assert!(!from_acpi_sec);
        assert_eq!(&fallback_sec.as_slice()[..4], b"NVGI");
    }

    #[test]
    fn zero_prefixed_bar0_prom_with_devinit_payload_falls_back_when_acpi_unavailable() {
        use super::{capture_rom_prom_or_acpi, vbios_devinit, GV100_DEVINIT_PROM_BYTES};
        use crate::rom_acquire::AcpiRomReadError;

        // Raw PROM whose first dword is zero, erased (`u32::MAX`), or matches `0xbad*`
        // must still reach `parse_devinit_from_rom` when it carries a valid BIT/Devinit
        // payload and ACPI `_ROM` is unavailable (`0x56`).
        for first_word in [0u32, u32::MAX, 0xbadf_1000] {
            let mut bar0 = std::vec![0u8; GV100_DEVINIT_PROM_BYTES];
            bar0[0..4].copy_from_slice(&first_word.to_le_bytes());
            write_minimal_devinit_payload(&mut bar0, 0x100, 0x0500, 0x0500);

            let (captured, from_acpi) = capture_rom_prom_or_acpi(
                |reg| read_bar0_word(&bar0, reg),
                |_, _| Err(AcpiRomReadError::Status(0x56)),
            )
            .expect("parseable raw BAR0 PROM must remain usable regardless of first dword");
            assert!(!from_acpi);
            assert!(!captured.from_acpi());
            assert_eq!(
                u32::from_le_bytes(captured.as_slice()[0..4].try_into().unwrap()),
                first_word
            );
            let parsed = vbios_devinit::parse_devinit_from_rom(captured.as_slice())
                .expect("zero-prefixed BAR0 fallback image must parse Devinit cleanly");
            assert_eq!(parsed.ucode_rom_offset, 0x0630);
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_gp10x_pmu_fallback(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    ws: &mut Workspace,
    scratch: &mut [u8],
    dma: LinuxDma,
    pci: *mut c_void,
) -> Result<(), i32> {
    let mut vaspace_buf = match HeapBuf::alloc(acr_unload::PMU_VASPACE_BYTES) {
        Some(buf) => buf,
        None => {
            let _ = dma.close();
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0006) };
            return Err(-12);
        }
    };
    const VASPACE_FB: u64 = 0x40000;
    let fb_bytes = guard
        .read(0x100_ce0)
        .map(|raw| nv_rs_core::mmu::vram::usable_bytes(raw))
        .unwrap_or(0);
    if fb_bytes != 0 && fb_bytes < VASPACE_FB + acr_unload::PMU_VASPACE_BYTES as u64 {
        let _ = dma.close();
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0007) };
        return Err(-22);
    }
    let mut inputs = gp104_devinit_inputs();
    inputs.acr = acr_unload::AcrBytes::GP10X;
    // VASPACE_FB places the PMU instance block and page tables in VRAM, matching
    // stock _nv052295rm mode 0 override (gpu_916=false, gpu_998=true -> c20+0x84=0
    // -> 0x10a054 TARGET=0 LOCAL_FB) instead of 0x3000_0000 (SYS_MEM_NONCOHERENT).
    inputs.gpu_998 = true;
    let mut falcon = acr_unload::PmuFalcon::default();
    let mut pmu_state = acr_unload::PmuState::default();
    let mut io = DevinitIo {
        guard,
        monotonic_timeout: false,
        dma: Some(dma),
        image: None,
        vaspace_fb: Some(VASPACE_FB),
        pci,
    };
    let status: Result<u32, u32> = match acr_unload::prepare_gp10x(&mut io, pack, ws, scratch) {
        Ok(Ok((mut image, rest))) => acr_unload::load_gp10x_type0(
            &mut io,
            pack,
            ws,
            &mut image,
            rest,
            &mut falcon,
            &mut pmu_state,
            &inputs,
            Some(vaspace_buf.as_mut_slice()),
            Some(VASPACE_FB),
            None,
        )
        .map(|status| status.0)
        .map_err(|_| 0x8000_00ff),
        Ok(Err(status)) => Ok(status.0),
        Err(_) => Err(0x8000_00ff),
    };
    let code = match status {
        Ok(code) => code,
        Err(code) => code,
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, code) };
    let dma = io.dma.take();
    drop(io);
    if let Ok(cpuctl) = guard.read(0x10_a100) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0010, cpuctl) };
    }
    if let Ok(mailbox) = guard.read(0x10_a040) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0011, mailbox) };
    }
    if let Ok(dma_base) = guard.read(0x10_a054) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0012, dma_base) };
    }
    if let Ok(dma_ctrl) = guard.read(0x10_a048) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0013, dma_ctrl) };
    }
    if let Ok(dma_en) = guard.read(0x10_a090) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0014, dma_en) };
    }
    if let Ok(idle) = guard.read(0x10_a04c) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0015, idle) };
    }
    if let Some(dma) = dma {
        let _ = dma.close();
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn send_gp104_acr_rpcs(
    guard: &mut LockedGpuRegisters,
    init: &mut nv_rs_core::gpu::pmu_init::Init,
    scratch: &mut [u8; nv_rs_core::gpu::pmu_init::MAX_FRAME],
    pci: *mut c_void,
) {
    use nv_rs_core::gpu::{
        pmu_command_memory::Allocation, pmu_dmem, pmu_fbq, pmu_queue, pmu_reply, wpr_blob,
    };

    let mut publisher = pmu_queue::Publisher::new(pmu_queue::GM200_QUEUES);
    let mut reply_rx = pmu_reply::Receiver::default();

    for step in 0u32..3 {
        let step_tag = step << 8;
        let seq = (step + 1) as u8;
        let mut payload = match step {
            0 => pmu_fbq::region_request(1, 0),
            1 => pmu_fbq::bootstrap_request(wpr_blob::FALCON_FECS, true),
            _ => pmu_fbq::bootstrap_request(wpr_blob::FALCON_GPCCS, true),
        };
        payload[4] = pmu_fbq::STATUS_PRESET;
        let offset = match init.command_memory.allocate(payload.len() as u16) {
            Allocation::Allocated { offset } => offset,
            Allocation::Pending | Allocation::Rejected(_) => {
                // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
                unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0x8000_0010 | step_tag) };
                return;
            }
        };
        if pmu_dmem::write_command(guard, &init.command_memory, offset, &payload).is_err() {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0x8000_0011 | step_tag) };
            return;
        }
        let frame = [
            payload[1],
            12,
            1,
            seq,
            0,
            payload[0],
            0,
            0,
            offset as u8,
            (offset >> 8) as u8,
            (offset >> 16) as u8,
            (offset >> 24) as u8,
        ];
        if publisher.publish(guard, init.queues[0], &frame).is_err() {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0x8000_0012 | step_tag) };
            return;
        }
        let mut retired = false;
        let mut logged_unknown = false;
        for _ in 0..500u32 {
            match reply_rx.receive(guard, init.queues[2], scratch) {
                Ok(Some(reply)) => {
                    let direct_acr =
                        reply.len() >= 4 && reply[0] == pmu_fbq::UNIT_ACR && reply[3] == seq;
                    let matched = match pmu_reply::classify(reply) {
                        Ok(pmu_reply::Message::Command { sequence, .. }) => sequence == seq,
                        _ => direct_acr,
                    };
                    if matched {
                        let _ = init.command_memory.release(offset);
                        retired = true;
                        break;
                    }
                    if !logged_unknown {
                        logged_unknown = true;
                        let word = |off: usize| -> u32 {
                            let b = |i: usize| u32::from(reply.get(off + i).copied().unwrap_or(0));
                            b(0) | (b(1) << 8) | (b(2) << 16) | (b(3) << 24)
                        };
                        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
                        unsafe {
                            nv_rs_bringup_note(pci, 0x4449_0036, word(0));
                            nv_rs_bringup_note(pci, 0x4449_0037, word(4));
                        }
                    }
                }
                // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
                Ok(None) => unsafe { nv_rs_os_busy_us(1000) },
                Err(_) => {
                    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
                    unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0x8000_0013 | step_tag) };
                    return;
                }
            }
        }
        if !retired {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0x8000_0065 | step_tag) };
            return;
        }
    }
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0031, 0) };
}

#[cfg(not(nv_rs_edu_guest))]
struct Gp104FbqIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    surface_fb: u64,
    cmd_buf: &'a mut [u8],
}

#[cfg(not(nv_rs_edu_guest))]
impl Gp104FbqIo<'_> {
    fn map_reg(offset: u32) -> u32 {
        use nv_rs_core::gpu::pmu_fbq;
        match offset {
            pmu_fbq::HPQ_HEAD => 0x10_a4a0,
            pmu_fbq::LPQ_HEAD => 0x10_a4a4,
            _ => offset,
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl nv_rs_core::gpu::pmu_fbq::Io for Gp104FbqIo<'_> {
    type Timeout = u32;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard
            .read(Self::map_reg(offset))
            .map_err(|_| NvStatus(0xffff))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(Self::map_reg(offset), value)
            .map_err(|_| NvStatus(0xffff))
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        let mut window = nv_rs_core::mmu::pramin::Window::new();
        let mut io = PraminRegisters { guard: self.guard };
        window
            .read(&mut io, self.surface_fb.wrapping_add(u64::from(offset)), out)
            .map_err(|_| NvStatus(0xffff))
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        pramin_write_and_flush(
            self.guard,
            self.surface_fb.wrapping_add(u64::from(offset)),
            bytes,
        )
        .map_err(|_| NvStatus(0xffff))
    }

    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; nv_rs_core::gpu::pmu_fbq::REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let total = header.len().checked_add(request.len()).ok_or(NvStatus(0x40))?;
        if total > self.cmd_buf.len() {
            return Err(NvStatus(0x40));
        }
        nv_rs_core::le::idx::zero(self.cmd_buf);
        nv_rs_core::le::idx::copy(&mut self.cmd_buf[..header.len()], header);
        nv_rs_core::le::idx::copy(&mut self.cmd_buf[header.len()..total], request);
        let addr = self.surface_fb.wrapping_add(u64::from(offset));
        pramin_write_and_flush(self.guard, addr, self.cmd_buf).map_err(|_| NvStatus(0xffff))
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let _ = self.guard.read(0x70_0000);
        Ok(())
    }

    fn timeout_start(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }

    fn timeout_check(&mut self, timeout: &mut u32, _line: u32) -> Result<NvStatus, NvStatus> {
        *timeout = timeout.wrapping_add(1);
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(100) };
        Ok(if *timeout >= 5000 {
            nv_rs_core::gpu::pmu_fbq::TIMEOUT
        } else {
            NvStatus::OK
        })
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        let h = self
            .guard
            .read(nv_rs_core::gpu::pmu_fbq::MSGQ_HEAD)
            .unwrap_or(0);
        let t = self
            .guard
            .read(nv_rs_core::gpu::pmu_fbq::MSGQ_TAIL)
            .unwrap_or(0);
        Ok(h != t)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        use nv_rs_core::gpu::{pmu_fbq, wpr_blob};
        Ok(match falcon {
            pmu_fbq::FALCON_FECS
            | pmu_fbq::FALCON_GPCCS
            | pmu_fbq::FALCON_SEC2
            | wpr_blob::FALCON_NVDEC => Some(false),
            _ => None,
        })
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }

    fn event(
        &mut self,
        _handler: Option<&'static nv_rs_core::gpu::pmu_events::Handler>,
        _message: &[u8; nv_rs_core::gpu::pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn with_saved_pramin_window<T>(
    guard: &mut LockedGpuRegisters,
    f: impl FnOnce(&mut LockedGpuRegisters) -> T,
) -> Option<T> {
    const NV_PBUS_BAR0_WINDOW: u32 = 0x1700;
    let saved = guard.read(NV_PBUS_BAR0_WINDOW).ok()?;
    let out = f(guard);
    let _ = guard.write(NV_PBUS_BAR0_WINDOW, saved);
    Some(out)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) struct Gp104LivePmu {
    surface_fb: u64,
    transport_buf: HeapBuf,
    cmd_buf: HeapBuf,
    i2c_fail_streak: u8,
    volt_loaded: bool,
    boot_logic_uv: u32,
    boot_sram_uv: u32,
    cur_uv: u32,
}

#[cfg(not(nv_rs_edu_guest))]
#[inline]
fn decode_gp104_pwm_uv(
    vp: nv_rs_core::rmapi::nvml_ctrl::VbiosVoltPwmV50,
    pwm0: u32,
    pwm1: u32,
) -> Option<u32> {
    if nv_rs_core::gpu::bar0_poll::is_pri_fault_word(pwm0)
        || nv_rs_core::gpu::bar0_poll::is_pri_fault_word(pwm1)
    {
        return None;
    }
    let period = pwm0 & 0x0fff;
    let duty = pwm1 & 0x0fff;
    if period < 32 || duty > period {
        return None;
    }
    let eff = if vp.offset_scale_uv < 0 {
        period - duty
    } else {
        duty
    };
    let delta = (i64::from(eff) * i64::from(vp.offset_scale_uv)) / i64::from(period);
    let uv = i64::from(vp.base_uv).checked_add(delta)?;
    (uv > 0 && uv <= 1_500_000).then_some(uv as u32)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn exec_gp104_volt_rpc(
    guard: &mut LockedGpuRegisters,
    surface_fb: u64,
    cmd_buf: &mut [u8],
    transport: &mut nv_rs_core::gpu::pmu_fbq::Transport,
    rpc: &mut [u8],
    scratch_bytes: usize,
    fixed_surface: Option<nv_rs_core::gpu::pmu_fbq::FixedSurface>,
) -> u32 {
    use nv_rs_core::gpu::pmu_fbq;
    let mut io = Gp104FbqIo {
        guard,
        surface_fb,
        cmd_buf,
    };
    let outcome = transport.execute_with_scratch_outcome(
        &mut io,
        pmu_fbq::Queue::Low,
        rpc,
        scratch_bytes,
        fixed_surface,
    );
    let reply = pmu_fbq::classify_pmu_fan_load_reply(outcome, transport.has_failed());
    match outcome.status {
        Ok(NvStatus::OK) if reply == pmu_fbq::PmuFanLoadReply::AckOk => 0,
        Ok(NvStatus::OK) => 0x0000_00c0,
        Ok(s) | Err(s) => s.0,
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_stage_two_single_rail_policies(
    guard: &mut LockedGpuRegisters,
    surface_fb: u64,
    cmd_buf: &mut [u8],
    ss: &mut [u8],
    transport: &mut nv_rs_core::gpu::pmu_fbq::Transport,
    active_rail_idx: u8,
) -> Result<(), u32> {
    use nv_rs_core::gpu::{pmu_fbq, pmu_volt};
    let pol_len = pmu_volt::SS_SIZE_VOLT_POLICY_SET as usize;
    nv_rs_core::le::idx::zero(&mut ss[..pol_len]);
    let Some(pol_hdr) = ss[..pmu_volt::VOLT_POLICY_HDR_BYTES]
        .first_chunk_mut::<{ pmu_volt::VOLT_POLICY_HDR_BYTES }>()
    else {
        return Err(0x1401);
    };
    pmu_volt::write_volt_policy_grp_hdr(pol_hdr, 0x03, active_rail_idx);
    let Some(pol0) = ss[0x10..].first_chunk_mut::<{ pmu_volt::VOLT_POLICY_ENTRY_BYTES }>() else {
        return Err(0x1401);
    };
    pmu_volt::write_volt_policy_single_rail_entry(pol0, 0x00);
    let Some(pol1) = ss[0x30..].first_chunk_mut::<{ pmu_volt::VOLT_POLICY_ENTRY_BYTES }>() else {
        return Err(0x1401);
    };
    pmu_volt::write_volt_policy_single_rail_entry(pol1, 0x01);
    if pramin_write_and_flush(
        guard,
        surface_fb.wrapping_add(u64::from(pmu_volt::SS_OFF_VOLT_POLICY_SET)),
        &ss[..pol_len],
    )
    .is_err()
    {
        return Err(0x1401);
    }
    let mut rpc_pol = pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_POLICY);
    let st = exec_gp104_volt_rpc(
        guard,
        surface_fb,
        cmd_buf,
        transport,
        &mut rpc_pol,
        pmu_volt::VOLT_POLICY_ENTRY_BYTES,
        pmu_fbq::FixedSurface::of_group_set(pmu_volt::UNIT_VOLT, pmu_volt::CLASS_VOLT_POLICY),
    );
    if st != 0 {
        return Err(0x1400 | (st & 0xff));
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn gp104_set_single_rail_step(
    guard: &mut LockedGpuRegisters,
    surface_fb: u64,
    cmd_buf: &mut [u8],
    ss: &mut [u8],
    transport: &mut nv_rs_core::gpu::pmu_fbq::Transport,
    rpc_buf: &mut [u8; nv_rs_core::gpu::pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE],
    rail_idx: u8,
    target_uv: u32,
) -> Result<(), u32> {
    use nv_rs_core::gpu::pmu_volt;
    gp104_stage_two_single_rail_policies(guard, surface_fb, cmd_buf, ss, transport, rail_idx)?;
    pmu_volt::init_volt_set_voltage_rpc(
        rpc_buf,
        pmu_volt::VOLT_CLIENT_PERF_CORE_VF_SEQ,
        rail_idx,
        target_uv,
    );
    let st = exec_gp104_volt_rpc(guard, surface_fb, cmd_buf, transport, rpc_buf, 0, None);
    if st != 0 {
        return Err(0x0200 | (st & 0xff));
    }
    // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond busy wait.
    unsafe { nv_rs_os_busy_us(2_000) };
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
impl Gp104LivePmu {
    /// Initializes 2-rail (`LOGIC` + `SRAM`) `RM_PMU_UNIT_VOLT` on the already-booted
    /// LS PMU and steps both rails in lockstep to `target_uv` (capped at `1.00 V`).
    /// Returns `Some(final_logic_uv)` only when both `VID0_PWM_1` and `VID1_PWM_1`
    /// physically reach the target within 25 mV and stay within 25 mV of each other.
    #[inline(never)]
    pub(crate) fn try_raise_volt_uv(
        &mut self,
        lease: &crate::gpu::GpuLease,
        vp: nv_rs_core::rmapi::nvml_ctrl::VbiosVoltPwmV50,
        target_uv: u32,
    ) -> Option<u32> {
        use nv_rs_core::gpu::gv100_p0_boost::{VID0_PWM_0, VID0_PWM_1};
        use nv_rs_core::gpu::{pmu_fbq, pmu_volt};
        const VID1_PWM_0: u32 = 0x2_0348;
        const VID1_PWM_1: u32 = 0x2_034c;
        const GP104_MAX_UV: u32 = 1_000_000;
        const STEP_UV: u32 = 25_000;

        let pci = lease.pci_token();
        let note = |tag: u32, val: u32| {
            // SAFETY: `pci` is valid for this GPU lease; note logs scalars only.
            unsafe { nv_rs_bringup_note(pci, tag, val) };
        };

        let mut ss_buf = HeapBuf::alloc(pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize)?;
        let mut rpc_heap = HeapBuf::alloc(pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE)?;
        // SAFETY: called in sleepable worker context with a valid `GpuLease`.
        let mut guard = unsafe { lease.lock_register_io() }.ok()?;
        let pwm0_l = guard.read(VID0_PWM_0).ok()?;
        let pwm1_l = guard.read(VID0_PWM_1).ok()?;
        let pwm0_s = guard.read(VID1_PWM_0).ok()?;
        let pwm1_s = guard.read(VID1_PWM_1).ok()?;
        let boot_logic_uv = decode_gp104_pwm_uv(vp, pwm0_l, pwm1_l)?;
        let boot_sram_uv = decode_gp104_pwm_uv(vp, pwm0_s, pwm1_s)?;
        let period_l = pwm0_l & 0x0fff;
        let period_s = pwm0_s & 0x0fff;

        // SAFETY: `run_gp104_pmu_fbq_bootstrap` verified alignment and initialized `Transport`.
        let transport = unsafe {
            &mut *self
                .transport_buf
                .ptr
                .as_ptr()
                .cast::<pmu_fbq::Transport>()
        };
        let ss = ss_buf.as_mut_slice();
        let rpc_buf: &mut [u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE] =
            rpc_heap.as_mut_slice().first_chunk_mut()?;

        let mut stage_err: u32 = 0;
        let out = with_saved_pramin_window(&mut guard, |guard| {
            let cmd_buf = self.cmd_buf.as_mut_slice();
            let bounds = (pmu_volt::MIN_SAFE_VOLT_UV, GP104_MAX_UV);

            // 1. VOLT_DEVICE: device 0 = VID0 (LOGIC, 0x04), device 1 = VID1 (SRAM, 0x05).
            let dev_len = pmu_volt::SS_SIZE_VOLT_DEVICE_SET as usize;
            nv_rs_core::le::idx::zero(&mut ss[..dev_len]);
            let dev_hdr: &mut [u8; pmu_volt::VOLT_DEVICE_HDR_BYTES] =
                ss[..pmu_volt::VOLT_DEVICE_HDR_BYTES].first_chunk_mut()?;
            pmu_volt::write_volt_device_grp_hdr(dev_hdr, 0x03);
            let dev0: &mut [u8; pmu_volt::VOLT_DEVICE_ENTRY_BYTES] = ss[0x10..].first_chunk_mut()?;
            pmu_volt::write_volt_device_pwm_entry_with_source(
                dev0,
                period_l,
                vp.base_uv,
                vp.offset_scale_uv,
                bounds,
                0x04,
            );
            let dev1: &mut [u8; pmu_volt::VOLT_DEVICE_ENTRY_BYTES] = ss[0x50..].first_chunk_mut()?;
            pmu_volt::write_volt_device_pwm_entry_with_source(
                dev1,
                period_s,
                vp.base_uv,
                vp.offset_scale_uv,
                bounds,
                0x05,
            );
            if pramin_write_and_flush(
                guard,
                self.surface_fb.wrapping_add(u64::from(pmu_volt::SS_OFF_VOLT_DEVICE_SET)),
                &ss[..dev_len],
            )
            .is_err()
            {
                stage_err = 0x1301 << 16;
                return None;
            }
            let mut rpc_grp = pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_DEVICE);
            let st = exec_gp104_volt_rpc(
                guard,
                self.surface_fb,
                cmd_buf,
                transport,
                &mut rpc_grp,
                pmu_volt::VOLT_DEVICE_ENTRY_BYTES,
                pmu_fbq::FixedSurface::of_group_set(
                    pmu_volt::UNIT_VOLT,
                    pmu_volt::CLASS_VOLT_DEVICE,
                ),
            );
            if st != 0 {
                stage_err = (0x1302 << 16) | (st & 0xffff);
                return None;
            }

            // 2. VOLT_RAIL: rail 0 = LOGIC (dev 0), rail 1 = SRAM (dev 1). Sent twice.
            let rail_len = pmu_volt::SS_SIZE_VOLT_RAIL_SET as usize;
            nv_rs_core::le::idx::zero(&mut ss[..rail_len]);
            let rail_hdr: &mut [u8; pmu_volt::VOLT_RAIL_HDR_BYTES] =
                ss[..pmu_volt::VOLT_RAIL_HDR_BYTES].first_chunk_mut()?;
            pmu_volt::write_volt_rail_grp_hdr(rail_hdr, 0x03, 0x01);
            let rail0: &mut [u8; pmu_volt::VOLT_RAIL_ENTRY_BYTES] = ss[0x20..].first_chunk_mut()?;
            pmu_volt::write_volt_rail_entry(
                rail0,
                boot_logic_uv,
                &pmu_volt::VoltRailEquations::NONE,
                0x01,
                0x00,
            );
            let rail1: &mut [u8; pmu_volt::VOLT_RAIL_ENTRY_BYTES] = ss[0x70..].first_chunk_mut()?;
            pmu_volt::write_volt_rail_entry(
                rail1,
                boot_sram_uv,
                &pmu_volt::VoltRailEquations::NONE,
                0x02,
                0x01,
            );
            if pramin_write_and_flush(
                guard,
                self.surface_fb.wrapping_add(u64::from(pmu_volt::SS_OFF_VOLT_RAIL_SET)),
                &ss[..rail_len],
            )
            .is_err()
            {
                stage_err = 0x1201 << 16;
                return None;
            }
            for pass in 0u32..2 {
                let mut rpc_rail =
                    pmu_volt::build_volt_boardobjgrp_set_rpc(pmu_volt::CLASS_VOLT_RAIL);
                let st = exec_gp104_volt_rpc(
                    guard,
                    self.surface_fb,
                    cmd_buf,
                    transport,
                    &mut rpc_rail,
                    pmu_volt::VOLT_RAIL_ENTRY_BYTES,
                    pmu_fbq::FixedSurface::of_group_set(
                        pmu_volt::UNIT_VOLT,
                        pmu_volt::CLASS_VOLT_RAIL,
                    ),
                );
                if st != 0 {
                    stage_err = ((0x1202 + pass) << 16) | (st & 0xffff);
                    return None;
                }
            }

            // 3. VOLT_POLICY: two SINGLE_RAIL policies (0 = LOGIC rail 0, 1 = SRAM rail 1).
            if let Err(st) = gp104_stage_two_single_rail_policies(
                guard,
                self.surface_fb,
                cmd_buf,
                ss,
                transport,
                0x00,
            ) {
                stage_err = (0x1402 << 16) | (st & 0xffff);
                return None;
            }

            // 4. VOLT_LOAD.
            let mut rpc_load = pmu_volt::build_volt_load_rpc();
            let st = exec_gp104_volt_rpc(
                guard,
                self.surface_fb,
                cmd_buf,
                transport,
                &mut rpc_load,
                0,
                None,
            );
            if st != 0 {
                stage_err = (0x0301 << 16) | (st & 0xffff);
                return None;
            }

            // 5. Verify both rails respond with plausible live voltage.
            let mut rpc_get0 = pmu_volt::build_volt_rail_get_voltage_rpc(0);
            let st0 = exec_gp104_volt_rpc(
                guard,
                self.surface_fb,
                cmd_buf,
                transport,
                &mut rpc_get0,
                0,
                None,
            );
            if st0 != 0 {
                stage_err = (0x0401 << 16) | (st0 & 0xffff);
                return None;
            }
            let mut rpc_get1 = pmu_volt::build_volt_rail_get_voltage_rpc(1);
            let st1 = exec_gp104_volt_rpc(
                guard,
                self.surface_fb,
                cmd_buf,
                transport,
                &mut rpc_get1,
                0,
                None,
            );
            if st1 != 0 {
                stage_err = (0x0402 << 16) | (st1 & 0xffff);
                return None;
            }
            let get0 = pmu_volt::parse_volt_rail_get_voltage_reply(&rpc_get0);
            let get1 = pmu_volt::parse_volt_rail_get_voltage_reply(&rpc_get1);
            if !(500_000..=1_050_000).contains(&get0) || !(500_000..=1_050_000).contains(&get1) {
                stage_err = 0x0403 << 16;
                return None;
            }

            self.volt_loaded = true;
            self.boot_logic_uv = boot_logic_uv;
            self.boot_sram_uv = boot_sram_uv;
            let mut cur = boot_logic_uv.max(boot_sram_uv);
            self.cur_uv = cur;

            // 6. Step both rails up in lockstep: SRAM (1) FIRST, then LOGIC (0).
            let clamped = target_uv.clamp(pmu_volt::MIN_SAFE_VOLT_UV, GP104_MAX_UV);
            while cur < clamped {
                let next = cur.saturating_add(STEP_UV).min(clamped);
                if let Err(st) = gp104_set_single_rail_step(
                    guard,
                    self.surface_fb,
                    cmd_buf,
                    ss,
                    transport,
                    rpc_buf,
                    1,
                    next,
                )
                .and_then(|()| {
                    gp104_set_single_rail_step(
                        guard,
                        self.surface_fb,
                        cmd_buf,
                        ss,
                        transport,
                        rpc_buf,
                        0,
                        next,
                    )
                }) {
                    stage_err = (0x0201 << 16) | (st & 0xffff);
                    break;
                }
                cur = next;
                self.cur_uv = cur;
            }

            // 7. Read back both physical PWM registers and enforce lockstep gate.
            let final_l = guard
                .read(VID0_PWM_1)
                .ok()
                .and_then(|d| decode_gp104_pwm_uv(vp, pwm0_l, d))
                .unwrap_or(0);
            let final_s = guard
                .read(VID1_PWM_1)
                .ok()
                .and_then(|d| decode_gp104_pwm_uv(vp, pwm0_s, d))
                .unwrap_or(0);
            note(0x4449_007a, final_l);
            note(0x4449_007b, final_s);

            if stage_err == 0
                && final_l >= clamped.saturating_sub(STEP_UV)
                && final_s >= clamped.saturating_sub(STEP_UV)
                && final_l.abs_diff(final_s) <= STEP_UV
            {
                return Some(final_l);
            }

            // Lockstep or RPC check failed: roll LOGIC (0) DOWN first, then SRAM (1).
            if stage_err == 0 {
                stage_err = 0x0202 << 16;
            }
            let boot_max = boot_logic_uv.max(boot_sram_uv);
            let mut down = cur;
            while down > boot_max {
                down = down.saturating_sub(STEP_UV).max(boot_max);
                let _ = gp104_set_single_rail_step(
                    guard,
                    self.surface_fb,
                    cmd_buf,
                    ss,
                    transport,
                    rpc_buf,
                    0,
                    down,
                );
                let _ = gp104_set_single_rail_step(
                    guard,
                    self.surface_fb,
                    cmd_buf,
                    ss,
                    transport,
                    rpc_buf,
                    1,
                    down,
                );
            }
            let _ = gp104_set_single_rail_step(
                guard,
                self.surface_fb,
                cmd_buf,
                ss,
                transport,
                rpc_buf,
                0,
                boot_logic_uv,
            );
            let _ = gp104_set_single_rail_step(
                guard,
                self.surface_fb,
                cmd_buf,
                ss,
                transport,
                rpc_buf,
                1,
                boot_sram_uv,
            );
            self.cur_uv = boot_max;
            None
        })?;
        if stage_err != 0 {
            note(0x4449_0078, stage_err);
        }
        out
    }

    /// Steps both `LOGIC` and `SRAM` rails back down to boot voltage on teardown.
    #[inline(never)]
    pub(crate) fn restore_boot_volt(&mut self, lease: &crate::gpu::GpuLease) {
        use nv_rs_core::gpu::{pmu_fbq, pmu_volt};
        const STEP_UV: u32 = 25_000;
        let boot_max = self.boot_logic_uv.max(self.boot_sram_uv);
        if !self.volt_loaded || self.cur_uv <= boot_max {
            return;
        }
        let Some(mut ss_buf) = HeapBuf::alloc(pmu_volt::SS_SIZE_VOLT_POLICY_SET as usize) else {
            return;
        };
        let Some(mut rpc_heap) = HeapBuf::alloc(pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE) else {
            return;
        };
        let Some(rpc_buf) = rpc_heap
            .as_mut_slice()
            .first_chunk_mut::<{ pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE }>()
        else {
            return;
        };
        // SAFETY: called in sleepable worker context with a valid `GpuLease`.
        let Ok(mut guard) = (unsafe { lease.lock_register_io() }) else {
            return;
        };
        // SAFETY: `run_gp104_pmu_fbq_bootstrap` verified alignment and initialized `Transport`.
        let transport = unsafe {
            &mut *self
                .transport_buf
                .ptr
                .as_ptr()
                .cast::<pmu_fbq::Transport>()
        };
        let ss = ss_buf.as_mut_slice();
        let _ = with_saved_pramin_window(&mut guard, |guard| {
            let cmd_buf = self.cmd_buf.as_mut_slice();
            let mut down = self.cur_uv;
            while down > boot_max {
                down = down.saturating_sub(STEP_UV).max(boot_max);
                if gp104_set_single_rail_step(
                    guard,
                    self.surface_fb,
                    cmd_buf,
                    ss,
                    transport,
                    rpc_buf,
                    0,
                    down,
                )
                .and_then(|()| {
                    gp104_set_single_rail_step(
                        guard,
                        self.surface_fb,
                        cmd_buf,
                        ss,
                        transport,
                        rpc_buf,
                        1,
                        down,
                    )
                })
                .is_err()
                {
                    break;
                }
            }
            let _ = gp104_set_single_rail_step(
                guard,
                self.surface_fb,
                cmd_buf,
                ss,
                transport,
                rpc_buf,
                0,
                self.boot_logic_uv,
            );
            let _ = gp104_set_single_rail_step(
                guard,
                self.surface_fb,
                cmd_buf,
                ss,
                transport,
                rpc_buf,
                1,
                self.boot_sram_uv,
            );
            self.cur_uv = boot_max;
        });
    }

    /// Polls board power in milliwatts through the already-booted LS PMU FBQ session.
    #[inline(never)]
    pub(crate) fn poll_power_mw(
        &mut self,
        lease: &crate::gpu::GpuLease,
        cfg: nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221,
    ) -> Option<u32> {
        use nv_rs_core::gpu::{pmu_fbq, pmu_i2c};
        if self.i2c_fail_streak >= 3 {
            return None;
        }
        // SAFETY: called in sleepable worker/runtime context with a valid `GpuLease`.
        let mut guard = unsafe { lease.lock_register_io() }.ok()?;
        let pci = lease.pci_token();
        // SAFETY: `run_gp104_pmu_fbq_bootstrap` verified alignment and wrote an initialized
        // `pmu_fbq::Transport` into `self.transport_buf` before constructing `Gp104LivePmu`.
        let transport = unsafe {
            &mut *self
                .transport_buf
                .ptr
                .as_ptr()
                .cast::<pmu_fbq::Transport>()
        };
        let res = with_saved_pramin_window(&mut guard, |guard| {
            let mut io = Gp104FbqIo {
                guard,
                surface_fb: self.surface_fb,
                cmd_buf: self.cmd_buf.as_mut_slice(),
            };
            pmu_i2c::ina3221_read_board_power_fxp8_8(
                &mut io,
                transport,
                u32::from(cfg.port),
                cfg.addr_7bit,
                [
                    u32::from(cfg.shunts_fxp8_8[0]),
                    u32::from(cfg.shunts_fxp8_8[1]),
                    u32::from(cfg.shunts_fxp8_8[2]),
                ],
                100,
            )
        })?;
        match res {
            Ok(reading) => {
                if !reading.is_ti_3221() {
                    // SAFETY: `pci` is valid for this GPU lease; note logs scalars only.
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            0x5049_0002,
                            0x6000_0000
                                | (u32::from(reading.mfg_id) << 16)
                                | u32::from(reading.die_id),
                        );
                    }
                    return None;
                }
                self.i2c_fail_streak = 0;
                nv_rs_core::gpu::thermal_power::is_valid_power_mw(reading.total_mw)
                    .then_some(reading.total_mw)
            }
            Err(err) => {
                self.i2c_fail_streak = self.i2c_fail_streak.saturating_add(1);
                let code = match err {
                    nv_rs_core::gpu::pmgr_i2c::I2cError::Timeout => 0x5000_0001,
                    nv_rs_core::gpu::pmgr_i2c::I2cError::NoAck => 0x5000_0002,
                    nv_rs_core::gpu::pmgr_i2c::I2cError::InvalidPort => 0x5000_0003,
                    nv_rs_core::gpu::pmgr_i2c::I2cError::BusError => 0x5000_0004,
                    nv_rs_core::gpu::pmgr_i2c::I2cError::BusBusy => 0x5000_0005,
                    nv_rs_core::gpu::pmgr_i2c::I2cError::InvalidSample => 0x5000_0006,
                };
                // SAFETY: `pci` is valid for this GPU lease; note logs scalars only.
                unsafe { nv_rs_bringup_note(pci, 0x5049_0002, code) };
                if self.i2c_fail_streak == 1 {
                    let cpuctl = guard.read(0x10_a100).unwrap_or(0);
                    // SAFETY: `pci` is valid for this GPU lease; note logs scalars only.
                    unsafe { nv_rs_bringup_note(pci, 0x5049_0003, cpuctl) };
                }
                None
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_gp104_pmu_fbq_bootstrap(
    guard: &mut LockedGpuRegisters,
    pmu_surface_fb: u64,
    nvdec_wpr_addr: Option<u64>,
    pci: *mut c_void,
) -> Option<Gp104LivePmu> {
    use nv_rs_core::gpu::{pmu_fbq, wpr_blob};
    let Some(mut cmd_buf) = HeapBuf::alloc(pmu_fbq::COMMAND_ELEMENT as usize) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0060, 0x8000_0051) };
        return None;
    };
    let Some(transport_buf) = HeapBuf::alloc(mem::size_of::<pmu_fbq::Transport>()) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0060, 0x8000_0051) };
        return None;
    };
    if (transport_buf.ptr.as_ptr() as usize) % mem::align_of::<pmu_fbq::Transport>() != 0 {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0060, 0x8000_0040) };
        return None;
    }
    // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
    let transport = unsafe {
        let p = transport_buf.ptr.as_ptr().cast::<pmu_fbq::Transport>();
        p.write(pmu_fbq::Transport::default());
        &mut *p
    };
    let mut io = Gp104FbqIo {
        guard,
        surface_fb: pmu_surface_fb,
        cmd_buf: cmd_buf.as_mut_slice(),
    };
    let init_res = transport.receive_init(&mut io);
    let init_code = match init_res {
        Ok(s) => s.0,
        Err(s) => 0x8000_0000 | s.0,
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0060, init_code) };
    if init_res != Ok(NvStatus::OK) {
        return None;
    }
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe {
        nv_rs_bringup_note(pci, 0x4449_0063, io.guard.read(0x10_a4a0).unwrap_or(0));
        nv_rs_bringup_note(pci, 0x4449_0064, io.guard.read(0x10_a800).unwrap_or(0));
    }
    let fecs_res = transport.falcon_request(&mut io, pmu_fbq::FALCON_FECS, 0, (1, 0));
    let fecs_code = match fecs_res {
        Ok(s) => s.0,
        Err(s) => 0x8000_0000 | s.0,
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0061, fecs_code) };
    let gpccs_res = transport.falcon_request(&mut io, pmu_fbq::FALCON_GPCCS, 0, (1, 0));
    let gpccs_code = match gpccs_res {
        Ok(s) => s.0,
        Err(s) => 0x8000_0000 | s.0,
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0062, gpccs_code) };
    if let Some(nvdec_addr) = nvdec_wpr_addr {
        crate::pmu_bringup::nvdec_reset_for_lsfm(io.guard);
        let nvdec_res = transport.falcon_request(&mut io, wpr_blob::FALCON_NVDEC, 0, (1, 0));
        let nvdec_code = match nvdec_res {
            Ok(s) => s.0,
            Err(s) => 0x8000_0000 | s.0,
        };
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x5649_0001, nvdec_code) };
        if nvdec_res == Ok(NvStatus::OK) {
            let after = crate::pmu_bringup::nvdec_start_after_lsfm(io.guard, nvdec_addr);
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x5649_0002, after) };
        }
    }
    drop(io);
    Some(Gp104LivePmu {
        surface_fb: pmu_surface_fb,
        transport_buf,
        cmd_buf,
        i2c_fail_streak: 0,
        volt_loaded: false,
        boot_logic_uv: 0,
        boot_sram_uv: 0,
        cur_uv: 0,
    })
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn boot_gp104_pmu_and_bootstrap_gr(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    ws: &mut Workspace,
    region: nv_rs_core::gpu::gp106_acr::WprRegion,
    nvdec_wpr_addr: Option<u64>,
    vram_bytes: u64,
    pci: *mut c_void,
) -> Option<Gp104LivePmu> {
    use nv_rs_core::gpu::{
        gp106_wpr, pmu_bar2, pmu_dmem, pmu_fbq, pmu_init, pmu_level, pmu_ls_start, pmu_surface_size,
        wpr_blob,
    };
    use nv_rs_core::mmu::{self, ramin, Aperture, Architecture, Protection, Pte, K4};

    let Some(loader_rec) = pack.descriptor(gp106_wpr::PMU_LOADER) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0008) };
        return None;
    };
    let Some(mut loader_buf) = HeapBuf::alloc(loader_rec.header.decoded_size as usize) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0009) };
        return None;
    };
    let Some(boot) =
        pmu_level::pmu_boot_words_for(pack, gp106_wpr::PMU_LOADER, loader_buf.as_mut_slice(), ws)
    else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_000a) };
        return None;
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0038, boot.boot_vector) };

    let hs_image_fb = region.shadow.saturating_sub(0x4_0000) & !0xfff;
    let sec2_vaspace_fb = hs_image_fb.saturating_sub(0x1_0000) & !0xfff;
    let pmu_surface_fb = sec2_vaspace_fb.saturating_sub(0x21_0000) & !0xfff;
    let pmu_vaspace_fb = pmu_surface_fb.saturating_sub(0x1_0000) & !0xfff;
    let pmu_surface_bytes = pmu_surface_size::super_surface(0x1f, || false).bytes as u32;

    let Some(mut zero_page) = HeapBuf::alloc(0x1000) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0001) };
        return None;
    };
    nv_rs_core::le::idx::zero(zero_page.as_mut_slice());
    let mut off = 0u32;
    while off < pmu_surface_bytes {
        let chunk = (pmu_surface_bytes - off).min(0x1000) as usize;
        if pramin_write_and_flush(
            guard,
            pmu_surface_fb.wrapping_add(u64::from(off)),
            &zero_page.as_slice()[..chunk],
        )
        .is_err()
        {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0002) };
            return None;
        }
        off = off.wrapping_add(0x1000);
    }

    let surf_addr_bytes = [
        pmu_surface_fb as u8,
        (pmu_surface_fb >> 8) as u8,
        (pmu_surface_fb >> 16) as u8,
        (pmu_surface_fb >> 24) as u8,
        (pmu_surface_fb >> 32) as u8,
        (pmu_surface_fb >> 40) as u8,
        (pmu_surface_fb >> 48) as u8,
        (pmu_surface_fb >> 56) as u8,
    ];
    if pramin_write_and_flush(
        guard,
        pmu_surface_fb.wrapping_add(pmu_ls_start::SURFACE_ADDRESS_OFFSET),
        &surf_addr_bytes,
    )
    .is_err()
    {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_000b) };
        return None;
    }

    const PMU_VASPACE_PAGES: usize = 7;
    const PMU_VASPACE_BYTES: usize = PMU_VASPACE_PAGES * K4 as usize;
    let Some(mut vaspace_buf) = HeapBuf::alloc(PMU_VASPACE_BYTES) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0003) };
        return None;
    };
    nv_rs_core::le::idx::zero(vaspace_buf.as_mut_slice());
    let pages = [
        pmu_vaspace_fb,
        pmu_vaspace_fb + 0x1000,
        pmu_vaspace_fb + 0x2000,
        pmu_vaspace_fb + 0x3000,
        pmu_vaspace_fb + 0x4000,
        pmu_vaspace_fb + 0x5000,
    ];
    let pt1_phys = pmu_vaspace_fb + 0x6000;
    let table = vaspace_buf.as_mut_slice();
    let put_u64 = |buf: &mut [u8], pos: usize, val: u64| {
        for i in 0..8usize {
            buf[pos + i] = (val >> (i * 8)) as u8;
        }
    };
    put_u64(table, 0x208, pmu_bar2::VA_LIMIT);
    let Ok(pdb) = ramin::encode_pdb(
        Some(ramin::RootDescriptor {
            dma_address: pages[1],
            aperture: ramin::Aperture::Video,
            volatile: false,
        }),
        ramin::Target::Base,
        false,
        ramin::BaseFeatures {
            version2: true,
            big_page_64k: true,
        },
    ) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0004) };
        return None;
    };
    if pdb.apply_unpublished(&mut table[..K4 as usize]).is_err() {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0005) };
        return None;
    }
    for parent in 1..=3usize {
        put_u64(
            table,
            parent * K4 as usize,
            ((pages[parent + 1] >> 12) << 8) | 2,
        );
    }
    // PD0[32] -> PT0 (0x400_0000..0x420_0000), PD0[33] -> PT1 (0x420_0000..0x440_0000).
    put_u64(
        table,
        4 * K4 as usize + 32 * 16 + 8,
        ((pages[5] >> 12) << 8) | 2,
    );
    put_u64(
        table,
        4 * K4 as usize + 33 * 16 + 8,
        ((pt1_phys >> 12) << 8) | 2,
    );
    let total_pages = u64::from(pmu_surface_bytes).div_ceil(K4);
    for page in 0..total_pages {
        let Ok(entry) = mmu::encode_pte(
            Architecture::Pascal,
            Pte {
                address: pmu_surface_fb + page * K4,
                aperture: Aperture::Video,
                protection: Protection::ReadWriteAtomic,
                cached: true,
                access_counters_disabled: false,
            },
            K4,
        ) else {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_000c) };
            return None;
        };
        let slot = if page < 512 {
            5 * K4 as usize + (page * 8) as usize
        } else {
            6 * K4 as usize + ((page - 512) * 8) as usize
        };
        put_u64(table, slot, entry);
    }
    if pramin_write_and_flush(guard, pmu_vaspace_fb, table).is_err() {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0005) };
        return None;
    }

    // Program PMU TRANSCFG DMA apertures and bind the virtual surface instance block
    // via NV_PPWR_PMU_NEW_INSTBLK (0x10a480, _nv052277rm / pmu_ls_start::bind).
    for (index, word) in [4u32, 0, 4, 5, 6].into_iter().enumerate() {
        let _ = guard.write(0x10_ae00 + (index as u32) * 4, word);
    }
    if let Ok(v) = guard.read(pmu_ls_start::ITFEN) {
        let _ = guard.write(pmu_ls_start::ITFEN, v | 1);
    }
    if let Ok(v) = guard.read(pmu_ls_start::DEBUG1) {
        let _ = guard.write(pmu_ls_start::DEBUG1, v | 0x1_0000);
    }
    let _ = guard.write(
        pmu_ls_start::INSTANCE,
        ((pmu_vaspace_fb >> 12) as u32 & 0x0fff_ffff) | 0x4000_0000,
    );
    for _ in 0..10_000u32 {
        if let Ok(dc) = guard.read(pmu_ls_start::BIND_STATE) {
            match (dc >> 12) & 7 {
                2 => {
                    let _ = guard.write(pmu_ls_start::CTXACK, 1);
                }
                5 => {
                    let _ = guard.write(pmu_ls_start::CTXACK, 2);
                }
                _ => {}
            }
            if dc & 2 != 0 {
                break;
            }
        }
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = guard.write(pmu_ls_start::IRQSCLR, pmu_ls_start::IRQ_CONTEXT_SWITCH);
    let _ = guard.write(0x100_cb8, (((pmu_vaspace_fb >> 12) as u32) << 4) | 1);
    let _ = guard.write(0x100_cbc, pmu_bar2::INVALIDATE_SPACE);
    for _ in 0..10_000u32 {
        if let Ok(v) = guard.read(0x100_cbc) {
            if v & 0x8000_0000 == 0 {
                break;
            }
        }
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(1) };
    }

    let hwcfg = guard.read(0x10_a108).unwrap_or(0);
    let dmem_bytes = wpr_blob::dmem_bytes(hwcfg);
    let clock_khz = match pmu_level::clock_domain_13_khz(guard, false, false) {
        Ok(Ok(khz)) if khz != 0 => khz,
        _ => 405_000,
    };
    let cpu_frequency_hz = clock_khz.wrapping_mul(1000);
    let _ = guard.read(0x13_73a0);
    let fuse_21c04 = guard.read(0x2_1c04).unwrap_or(1);
    let flags = if fuse_21c04 & 1 == 0 { 4 } else { 0 };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe {
        nv_rs_bringup_note(pci, 0x4449_0045, cpu_frequency_hz);
        nv_rs_bringup_note(pci, 0x4449_0055, flags);
        nv_rs_bringup_note(pci, 0x4449_0056, fuse_21c04);
    }
    let args = pmu_ls_start::Arguments {
        cpu_frequency_hz,
        surface_address: pmu_bar2::VA_START,
        surface_params: (pmu_ls_start::DMA_INDEX_VIRTUAL << 29) | pmu_surface_bytes,
        flags,
        word_cb0: 0,
    }
    .to_bytes();
    // Exact GP104 _nv013372rm physical DMEM write: on GP104 DMVACTL (0x10a268) is 0,
    // so setting DMEMC bit 28 (VA) via GV100 pmu_dmem::write_dmem drops the write.
    let args_off = dmem_bytes.wrapping_sub(0x30);
    if guard
        .write(0x10_a1c0, (args_off & 0xfffc) | (1 << 24))
        .is_err()
    {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0006) };
        return None;
    }
    for word in args.chunks_exact(4) {
        let w = u32::from(word[0])
            | (u32::from(word[1]) << 8)
            | (u32::from(word[2]) << 16)
            | (u32::from(word[3]) << 24);
        if guard.write(0x10_a1c4, w).is_err() {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0006) };
            return None;
        }
    }

    // Apply stock pmu_ls_start::gating writes and clear stale interrupt status before start.
    let _ = guard.write(0x10_a134, 0x2_0008);
    let _ = guard.write(0x10_aa74, 0);
    let _ = guard.write(0x10_ae74, 0);
    let _ = guard.write(0x10_aa70, 0x45);
    let _ = guard.write(0x10_a004, 0xffff);
    let _ = guard.write(0x10_a014, 0xffff);
    let _ = guard.write(0x10_a01c, 0xff81_ff52);
    let _ = guard.write(0x10_a010, 0xf3);
    // Exact _nv052256rm start sequence: BOOTVEC, CPUCTL |= 2, CPUCTL_ALIAS |= 2, OS.
    let _ = guard.write(0x10_a104, boot.boot_vector);
    if let Ok(v) = guard.read(0x10_a100) {
        let _ = guard.write(0x10_a100, v | 2);
    }
    if let Ok(v) = guard.read(0x10_a130) {
        let _ = guard.write(0x10_a130, v | 2);
    }
    let _ = guard.write(0x10_a080, boot.os_version);

    let mut msg_ready = false;
    for _ in 0..500u32 {
        if pmu_dmem::messages_queued(guard).unwrap_or(false) {
            msg_ready = true;
            break;
        }
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(1000) };
    }
    if !msg_ready {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe {
            nv_rs_bringup_note(pci, 0x4449_0030, 0x65);
            nv_rs_bringup_note(pci, 0x4449_0032, guard.read(0x10_a100).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0033, guard.read(0x10_a040).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0034, guard.read(0x10_a4c8).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0035, guard.read(0x10_a4cc).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0039, guard.read(0x10_a044).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_003a, guard.read(0x10_a0dc).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_003b, guard.read(0x10_a0d0).unwrap_or(0));
            let trace_idx = guard.read(0x10_a148).unwrap_or(0);
            nv_rs_bringup_note(pci, 0x4449_003c, trace_idx);
            let _ = guard.write(0x10_a148, 0);
            nv_rs_bringup_note(pci, 0x4449_003d, guard.read(0x10_a14c).unwrap_or(0));
            let _ = guard.write(0x10_a148, 1);
            nv_rs_bringup_note(pci, 0x4449_0044, guard.read(0x10_a14c).unwrap_or(0));
            let _ = guard.write(0x10_a148, 2);
            nv_rs_bringup_note(pci, 0x4449_0053, guard.read(0x10_a14c).unwrap_or(0));
            let _ = guard.write(0x10_a148, 3);
            nv_rs_bringup_note(pci, 0x4449_0054, guard.read(0x10_a14c).unwrap_or(0));
            let cur = (trace_idx >> 8) & 0x1f;
            for k in 1..=4u32 {
                let _ = guard.write(0x10_a148, cur.wrapping_sub(k) & 0x1f);
                nv_rs_bringup_note(pci, 0x4449_0045 + k, guard.read(0x10_a14c).unwrap_or(0));
            }
            nv_rs_bringup_note(pci, 0x4449_003e, guard.read(0x10_a104).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_003f, guard.read(0x10_a10c).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0040, guard.read(0x10_a008).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0041, guard.read(0x10_a054).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0042, guard.read(0x10_a480).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0043, guard.read(0x10_ac0c).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_004a, hwcfg);
            nv_rs_bringup_note(pci, 0x4449_004b, guard.read(0x10_a268).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_004c, guard.read(0x100_c90).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_004d, guard.read(0x100_c94).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0051, guard.read(0x9400).unwrap_or(0));
            let _ = guard.write(0x10_a1c0, (args_off & 0xfffc) | (1 << 25));
            nv_rs_bringup_note(pci, 0x4449_0052, guard.read(0x10_a1c4).unwrap_or(0));
            for i in 0..4u32 {
                nv_rs_bringup_note(
                    pci,
                    0x4449_0057 + i,
                    guard.read(0x10_a740 + i * 4).unwrap_or(0),
                );
            }
        }
        let mut msgq_probe = [0u8; 4];
        let mut window = nv_rs_core::mmu::pramin::Window::new();
        let mut io = PraminRegisters {
            guard: &mut *guard,
        };
        if window
            .read(
                &mut io,
                pmu_surface_fb.wrapping_add(u64::from(pmu_fbq::MSGQ_OFFSET)),
                &mut msgq_probe,
            )
            .is_ok()
        {
            let word = u32::from(msgq_probe[0])
                | (u32::from(msgq_probe[1]) << 8)
                | (u32::from(msgq_probe[2]) << 16)
                | (u32::from(msgq_probe[3]) << 24);
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_004e, word) };
        }
        return None;
    }
    let msg_head = guard.read(0x10_a4c8).unwrap_or(0);
    if msg_head < 0x100 {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe {
            nv_rs_bringup_note(pci, 0x4449_0030, 0x7000_0000 | msg_head);
            nv_rs_bringup_note(pci, 0x4449_0032, guard.read(0x10_a100).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0033, guard.read(0x10_a040).unwrap_or(0));
            nv_rs_bringup_note(pci, 0x4449_0034, msg_head);
            nv_rs_bringup_note(pci, 0x4449_0035, guard.read(0x10_a4cc).unwrap_or(0));
        }
        let live_pmu = run_gp104_pmu_fbq_bootstrap(guard, pmu_surface_fb, nvdec_wpr_addr, pci);
        if pack.descriptor(0x114_aca0).is_some() {
            crate::pmu_bringup::runtime_nvenc_boot_with_descs(
                guard,
                pack,
                vram_bytes,
                [true, true, false],
                0x114_add8,
                0x114_aca0,
            );
        }
        return live_pmu;
    }

    let Some(scratch_buf) = HeapBuf::alloc(pmu_init::MAX_FRAME) else {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0x8000_0007) };
        return None;
    };
    let scratch_arr: &mut [u8; pmu_init::MAX_FRAME] =
        // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
        unsafe { &mut *(scratch_buf.ptr.as_ptr() as *mut [u8; pmu_init::MAX_FRAME]) };
    let mut init_rx = pmu_init::Receiver::default();
    let mut init = match pmu_dmem::receive_init(&mut init_rx, guard, dmem_bytes, scratch_arr) {
        Ok(init) => init,
        Err(err) => {
            let code = match err {
                pmu_init::Error::Read(_) => 0x8000_0021,
                pmu_init::Error::InvalidFrame => 0x8000_0022,
                pmu_init::Error::Firmware(fw) => 0x8000_0100 | u32::from(fw),
                pmu_init::Error::InvalidDmem => 0x8000_0023,
                pmu_init::Error::CommandMemory(_) => 0x8000_0024,
                pmu_init::Error::TailUncertain(_) => 0x8000_0025,
                pmu_init::Error::AlreadyReceived => 0x8000_0026,
            };
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe {
                nv_rs_bringup_note(pci, 0x4449_0030, code);
                nv_rs_bringup_note(pci, 0x4449_0032, guard.read(0x10_a100).unwrap_or(0));
                nv_rs_bringup_note(pci, 0x4449_0033, guard.read(0x10_a040).unwrap_or(0));
                nv_rs_bringup_note(pci, 0x4449_0034, guard.read(0x10_a4c8).unwrap_or(0));
                nv_rs_bringup_note(pci, 0x4449_0035, guard.read(0x10_a4cc).unwrap_or(0));
            }
            return None;
        }
    };
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0030, 0) };
    send_gp104_acr_rpcs(guard, &mut init, scratch_arr, pci);
    None
}

#[cfg(not(nv_rs_edu_guest))]
struct Gp104GoldenInner {
    netlist_buf: HeapBuf,
    bundle_range: (usize, usize),
    ctx_range: (usize, usize),
    method_range: (usize, usize),
    veid_range: (usize, usize),
    gpc_tpc_counts: [u8; 32],
    gpc_count: u8,
    tpc_count: u8,
    pascal: nv_rs_core::gpu::gr_golden::PascalTopology,
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) struct Gp104Golden {
    meta: HeapBuf,
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for Gp104Golden {
    fn drop(&mut self) {
        // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
        unsafe { core::ptr::drop_in_place(self.meta.ptr.as_ptr().cast::<Gp104GoldenInner>()) };
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl Gp104Golden {
    fn inner(&self) -> &Gp104GoldenInner {
        // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
        unsafe { &*self.meta.ptr.as_ptr().cast::<Gp104GoldenInner>() }
    }

    pub(crate) fn pascal(&self) -> &nv_rs_core::gpu::gr_golden::PascalTopology {
        &self.inner().pascal
    }

    pub(crate) fn regions(&self) -> nv_rs_core::gpu::gr_golden::GoldenRegions<'_> {
        let inner = self.inner();
        let bytes = inner.netlist_buf.as_slice();
        let slice = |(off, len): (usize, usize)| bytes.get(off..off + len).unwrap_or(&[]);
        nv_rs_core::gpu::gr_golden::GoldenRegions {
            sw_bundle_init: slice(inner.bundle_range),
            sw_ctx_load: slice(inner.ctx_range),
            sw_method_init: slice(inner.method_range),
            sw_veid_bundle_init: slice(inner.veid_range),
            gpc_tpc_counts: inner.gpc_tpc_counts,
            gpc_count: inner.gpc_count,
            tpc_count: inner.tpc_count,
        }
    }
}

/// Decode GP104 netlist `0x11484f8`, run Pascal PGRAPH pre-init (`gp100_gr_init::init_pascal`),
/// clear FECS_CTXSW_CONTROL bit 31 + send FECS watchdog, and return the live topology.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn prepare_gp104_golden(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    pci: *mut c_void,
) -> Option<Gp104Golden> {
    use nv_rs_core::gpu::{firmware_unpack, gp100_gr_init, gr_golden, gr_netlist};

    struct GrInitIo<'a> {
        guard: &'a mut LockedGpuRegisters,
    }
    impl gr_golden::Io for GrInitIo<'_> {
        fn read32(&mut self, offset: u32) -> u32 {
            self.guard.read(offset).unwrap_or(u32::MAX)
        }
        fn write32(&mut self, offset: u32, value: u32) {
            let _ = self.guard.write(offset, value);
        }
        fn delay_us(&mut self, us: u32) {
            // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
            unsafe { nv_rs_os_busy_us(us) };
        }
    }

    const GP104_NETLISTID: u32 = 0x114_84f8;
    let rec = pack.descriptor(GP104_NETLISTID)?;
    let decoded_len = rec.header.decoded_size as usize;
    let mut netlist_buf = HeapBuf::alloc(decoded_len)?;
    let ws_buf = HeapBuf::alloc(mem::size_of::<Workspace>())?;
    let meta = HeapBuf::alloc(mem::size_of::<Gp104GoldenInner>())?;
    if (meta.ptr.as_ptr() as usize) % mem::align_of::<Gp104GoldenInner>() != 0 {
        return None;
    }
    // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
    let ws = unsafe { &mut *ws_buf.ptr.as_ptr().cast::<Workspace>() };
    firmware_unpack::unpack(
        rec.header,
        rec.stored,
        netlist_buf.as_mut_slice(),
        ws,
        firmware_unpack::Limits {
            max_output: decoded_len,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .ok()?;

    let base_ptr = netlist_buf.as_slice().as_ptr() as usize;
    let parsed = gr_netlist::Netlist::parse(
        netlist_buf.as_slice(),
        gr_netlist::Limits {
            max_bytes: decoded_len,
            max_regions: 4096,
        },
    )
    .ok()?;
    let range_of = |id: u32| -> (usize, usize) {
        parsed
            .get(id)
            .map_or((0, 0), |r| (r.bytes.as_ptr() as usize - base_ptr, r.bytes.len()))
    };
    let bundle_range = range_of(4);
    let ctx_range = range_of(5);
    let method_range = range_of(7);
    let veid_range = range_of(0x1c);

    let non_ctx = parsed.get(6)?;
    let mut gr_io = GrInitIo { guard };
    let topo = match gp100_gr_init::init_pascal(&mut gr_io, non_ctx.bytes, 3) {
        Ok(topo) => {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0066, 0) };
            topo
        }
        Err(st) => {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0066, st.0) };
            return None;
        }
    };

    // `_nv041053rm`: clear bit 31 of FECS_CTXSW_CONTROL, then send FECS METHOD_WATCHDOG (0x21).
    if let Ok(ctl) = guard.read(0x40_9044) {
        let _ = guard.write(0x40_9044, ctl & 0x7fff_ffff);
    }
    let _ = guard.write(0x40_9800, 0);
    let _ = guard.write(0x40_9500, 0x3fff_ffff);
    let _ = guard.write(0x40_9504, 0x21);

    let p = meta.ptr.as_ptr().cast::<Gp104GoldenInner>();
    let mut gpc_tpc_counts = [0u8; 32];
    nv_rs_core::le::idx::copy(&mut gpc_tpc_counts, &topo.tpcs);
    // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
    unsafe {
        (&raw mut (*p).netlist_buf).write(netlist_buf);
        (&raw mut (*p).bundle_range).write(bundle_range);
        (&raw mut (*p).ctx_range).write(ctx_range);
        (&raw mut (*p).method_range).write(method_range);
        (&raw mut (*p).veid_range).write(veid_range);
        (&raw mut (*p).gpc_tpc_counts).write(gpc_tpc_counts);
        (&raw mut (*p).gpc_count).write(topo.gpc_count);
        (&raw mut (*p).tpc_count).write(topo.tpc_count);
        (&raw mut (*p).pascal).write(topo.pascal);
    }
    let packed_topo = u32::from(topo.gpc_count)
        | (u32::from(topo.tpc_count) << 8)
        | (u32::from(topo.pascal.min_tpc_per_ppc) << 16)
        | (u32::from(topo.pascal.max_tpc_per_ppc) << 24);
    // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
    unsafe { nv_rs_bringup_note(pci, 0x4449_0065, packed_topo) };
    Some(Gp104Golden { meta })
}

/// GP102..GP108 ACR **Load** (`_nv016931rm` → `_nv016741rm`, image
/// type 0): prepare the bundle `0x1143150` HS image and launch it
/// through SEC2 (`_nv028470rm`) when `gp104-runtime.fw` WPR records are
/// present, or fall back to the PMU launcher. Returns `0` on success.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
/// Query FECS golden context size on GP104 after SEC2 ACR Load via CTXSW_MAILBOX(0)
/// (`0x40_9800`) instead of `FALCON_MAILBOX0` (`0x40_9040`), polling up to 10 ms.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn gp104_discover_fecs_ctx_size(guard: &mut LockedGpuRegisters) -> u64 {
    let _ = guard.write(0x40_9800, 0);
    let _ = guard.write(0x40_9500, 0);
    let _ = guard.write(
        0x40_9504,
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE,
    );
    let mut fecs_size = guard.read(0x40_9800).unwrap_or(0);
    if fecs_size == 0 {
        for _ in 0..1000u32 {
            // SAFETY: constant delay microsecond wait with no pointer arguments.
            unsafe { nv_rs_os_busy_us(10) };
            let v = guard.read(0x40_9800).unwrap_or(0);
            if v != 0 {
                fecs_size = v;
                break;
            }
        }
    }
    if fecs_size >= 0x1000 && fecs_size != u32::MAX && (fecs_size & 0xffff_0000) != 0xbadf_0000 {
        u64::from(fecs_size)
    } else {
        0x18_0000
    }
}

/// Run the GP104 NVDEC HS VPR scrubber (`_nv018229rm` bundle `0x1146f18`) when VPR is
/// enabled (`VPR_INFO[2]` bit 4 = `IN_USE`), matching stock `_nv045404rm` / `_nv045174rm` /
/// `_nv046026rm` / `_nv044383rm`.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn run_gp104_vpr_scrubber(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    ws: &mut Workspace,
    pci: *mut c_void,
) {
    use nv_rs_core::gpu::{falcon_imem, firmware_signature, firmware_unpack::Role};

    struct NvdecIo<'a> {
        guard: &'a mut LockedGpuRegisters,
    }
    impl RegisterIo for NvdecIo<'_> {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.guard
                .read(flcn::NVDEC_BASE.wrapping_add(offset))
                .map_err(|_| NvStatus(0x0f))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.guard
                .write(flcn::NVDEC_BASE.wrapping_add(offset), value)
                .map_err(|_| NvStatus(0x0f))
        }
    }

    let vpr_ctrl = guard
        .write(flcn::VPR_INDEX, 2)
        .and_then(|()| guard.read(flcn::VPR_INDEX))
        .unwrap_or(0);
    if (vpr_ctrl & 0x10) == 0 {
        return;
    }
    let Some(image_rec) = pack.tagged(flcn::BUNDLE_260_GP104, 0x23) else {
        return;
    };
    let Ok(alloc_bytes) = image_rec.header.allocation_size(Role::Primary) else {
        return;
    };
    let Some(total) = alloc_bytes.checked_add(flcn::SCRATCH_TAIL_BYTES) else {
        return;
    };
    let Some(mut image_buf) = HeapBuf::alloc(total) else {
        return;
    };
    let slot_3d8 = guard.read(flcn::REG_21644).unwrap_or(0) & 1 == 0;
    let Ok(Ok(prepared)) = flcn::prepare(
        pack,
        flcn::BUNDLE_260_GP104,
        slot_3d8,
        ws,
        image_buf.as_mut_slice(),
    ) else {
        return;
    };
    let debug_fuse = (guard.read(flcn::REG_10AC08).unwrap_or(0) >> 20) & 1 != 0;
    let sig_len = prepared.signature_bytes as usize;
    let Some(prod_sig) = prepared.production_signature.get(..sig_len) else {
        return;
    };
    let Some(dbg_sig) = prepared.debug_signature.get(..sig_len) else {
        return;
    };
    if firmware_signature::apply(
        prepared.image,
        prod_sig,
        dbg_sig,
        firmware_signature::Policy {
            debug_fuse,
            signature_version: 0,
            maximum_version: prepared.versions[0],
            signature_count: prepared.signature_count,
            signature_bytes: prepared.signature_bytes,
            patch_location: prepared.patch_location,
            patch_index: prepared.patch_index,
        },
    )
    .is_err()
    {
        return;
    }

    // Wait for NVDEC scrub completion (`DMACTL` bits 2:1 clear, up to 100 ms).
    for _ in 0..10_000u32 {
        match guard.read(flcn::NVDEC_BASE + flcn::DMACTL) {
            Ok(v) if (v & 6) == 0 => break,
            _ => {
                // SAFETY: `nv_rs_os_busy_us` takes a scalar microsecond delay.
                unsafe { nv_rs_os_busy_us(10) };
            }
        }
    }

    let _ = guard.write(flcn::NVDEC_BASE + flcn::IRQMCLR, 0xffff_ffff);
    if let Ok(v) = guard.read(flcn::NVDEC_BASE2 + flcn::BASE2_24) {
        let _ = guard.write(flcn::NVDEC_BASE2 + flcn::BASE2_24, v | 0x80);
    }
    let _ = guard.write(flcn::NVDEC_BASE + flcn::DMACTL, 0);

    let [code, code_bytes, data, data_bytes, _, secure, secure_bytes, ..] = prepared.layout.0;
    let max_imem_words = guard
        .read(flcn::NVDEC_BASE + 0x108)
        .map(|hwcfg| (hwcfg & 0x1ff) << 6)
        .unwrap_or(0);
    let Some(code_src) = prepared
        .image
        .get((code & !3) as usize..)
        .filter(|s| s.len() >= (code_bytes & !3) as usize)
    else {
        return;
    };
    let Some(secure_src) = prepared
        .image
        .get((secure & !3) as usize..)
        .filter(|s| s.len() >= (secure_bytes & !3) as usize)
    else {
        return;
    };
    let Some(data_src) = prepared
        .image
        .get((data & !3) as usize..)
        .and_then(|s| s.get(..data_bytes as usize))
    else {
        return;
    };
    {
        let mut io = NvdecIo { guard };
        if falcon_imem::load(
            &mut io,
            code_src,
            falcon_imem::Transfer {
                destination: 0,
                bytes: code_bytes,
                secure: 0,
                tag: code,
                port: 0,
            },
            max_imem_words,
        )
        .is_err()
        {
            return;
        }
        if falcon_imem::load(
            &mut io,
            secure_src,
            falcon_imem::Transfer {
                destination: code_bytes.wrapping_add(0xff) & !0xff,
                bytes: secure_bytes,
                secure: 1,
                tag: secure,
                port: 0,
            },
            max_imem_words,
        )
        .is_err()
        {
            return;
        }
    }

    // Load DMEM at offset 0 via the shared `falcon_dmem` helper (#5030).
    if data_bytes != 0 {
        let port = nv_rs_core::gpu::falcon_dmem::Port::plain(flcn::NVDEC_BASE);
        let _ = nv_rs_core::gpu::falcon_dmem::write(guard, port, 0, data_src);
    }

    let _ = guard.write(flcn::NVDEC_BASE + flcn::BOOTVEC, 0);
    let cpuctl = guard.read(flcn::NVDEC_BASE + flcn::CPUCTL).unwrap_or(0);
    if (cpuctl & flcn::CPUCTL_ALIAS_EN) != 0 {
        let _ = guard.write(flcn::NVDEC_BASE + flcn::CPUCTL_ALIAS, flcn::CPUCTL_STARTCPU);
    } else {
        let _ = guard.write(flcn::NVDEC_BASE + flcn::CPUCTL, flcn::CPUCTL_STARTCPU);
    }

    for _ in 0..(flcn::HALT_TIMEOUT_US / 100) {
        if let Ok(v) = guard.read(flcn::NVDEC_BASE + flcn::CPUCTL) {
            if (v & flcn::CPUCTL_HALTED) != 0 {
                break;
            }
        }
        // SAFETY: `nv_rs_os_busy_us` takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(100) };
    }

    let vpr_ctrl_after = guard
        .write(flcn::VPR_INDEX, 2)
        .and_then(|()| guard.read(flcn::VPR_INDEX))
        .unwrap_or(0);
    let mailbox0 = guard.read(flcn::NVDEC_BASE + flcn::MAILBOX0).unwrap_or(0);
    // SAFETY: `nv_rs_bringup_note` takes only the valid device pointer and scalar integers.
    unsafe {
        nv_rs_bringup_note(pci, 0x4449_002a, vpr_ctrl_after);
        nv_rs_bringup_note(pci, 0x4449_002b, mailbox0);
    }

    // Match `_nv044383rm` / `nvdec_hs_run::vpr_range_write(io, None, 0)`.
    let _ = guard.write(flcn::VPR_RANGE, 2);
    let _ = guard.write(flcn::VPR_RANGE, 3);
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn gp10x_acr_load(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    vram_bytes: u64,
) -> Result<Option<Gp104LivePmu>, i32> {
    let pci = guard.pci_token();
    if !acr_unload::records_present_gp10x(pack) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0001) };
        return Ok(None);
    }
    let scratch_len = match acr_unload::scratch_bytes_gp10x(pack) {
        Ok(len) => len,
        Err(_) => {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0002) };
            return Err(-22);
        }
    };
    // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
    let dma = match unsafe { LinuxDma::from_owned_pci(pci, 32) } {
        Ok(dma) => dma,
        Err(_) => {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0003) };
            return Err(-5);
        }
    };
    let mut scratch = match HeapBuf::alloc(scratch_len) {
        Some(scratch) => scratch,
        None => {
            let _ = dma.close();
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0004) };
            return Err(-12);
        }
    };
    let ws_buf = match HeapBuf::alloc(mem::size_of::<Workspace>()) {
        Some(ws_buf) => ws_buf,
        None => {
            let _ = dma.close();
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, NOTE_ACR_GP10X, 0x8000_0005) };
            return Err(-12);
        }
    };
    // SAFETY: called within bring-up with validated live pci/DMA handles and scalar register arguments.
    let ws = unsafe { &mut *(ws_buf.ptr.as_ptr() as *mut Workspace) };
    // Enable all GPU engines in NV_PMC_ENABLE (matching stock OBJMC StateLoad
    // `mc_load::load` / `_nv043573rm`) before reading SEC2 HWCFG and staging WPR1.
    if let Ok(pmc) = guard.read(0x200) {
        // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
        unsafe { nv_rs_bringup_note(pci, 0x4449_004f, pmc) };
        let want = pmc | 0xffff_fffe;
        let _ = guard.write(0x200, want);
        // SAFETY: nv_rs_os_busy_us takes a scalar microsecond delay.
        unsafe { nv_rs_os_busy_us(2) };
        if let Ok(after) = guard.read(0x200) {
            // SAFETY: pci is valid for the duration of bring-up; nv_rs_bringup_note takes scalars only.
            unsafe { nv_rs_bringup_note(pci, 0x4449_0050, after) };
        }
    }
    // Release FECS/GPCCS ctxsw reset (_nv033330rm) so eager LS bootstrap can
    // scrub and load FECS and GPCCS inside WPR1.
    let _ = guard.write(0x40_9614, 0x70);
    let _ = guard.read(0x40_9614);
    let _ = guard.write(0x40_9614, 0x770);
    let _ = guard.read(0x40_9614);
    // Run the GP104 NVDEC HS VPR scrubber (`_nv018229rm` bundle `0x1146f18`, matching
    // `_nv045404rm` / `_nv045174rm` / `_nv046026rm` / `_nv044383rm`) if VBIOS/UEFI left
    // VPR enabled (bit 4 of `VPR_INFO[2]`), before staging WPR1.
    run_gp104_vpr_scrubber(guard, pack, ws, pci);
    let wpr = stage_gp104_wpr_shadow(guard, pack, ws, vram_bytes);
    if let Some((region, nvdec_wpr_addr)) = wpr {
        if nv_rs_core::gpu::gp106_acr::records_present(pack)
            && pack.tagged(acr_load::BUNDLE_BOOT_LOADER, 0x23).is_some()
        {
            if let Ok(code) = run_gp104_sec2_acr(guard, pack, ws, region, pci) {
                let _ = dma.close();
                let mut live_pmu = None;
                if code == 0 {
                    live_pmu = boot_gp104_pmu_and_bootstrap_gr(
                        guard,
                        pack,
                        ws,
                        region,
                        nvdec_wpr_addr,
                        vram_bytes,
                        pci,
                    );
                    start_gp104_fecs_gpccs(guard, pci);
                }
                return Ok(live_pmu);
            }
        }
    }
    let result = run_gp10x_pmu_fallback(guard, pack, ws, scratch.as_mut_slice(), dma, pci);
    if result.is_ok() && wpr.is_some() {
        start_gp104_fecs_gpccs(guard, pci);
    }
    result.map(|()| None)
}

pub(crate) fn gp104_runtime_vram(
    guard: &mut LockedGpuRegisters,
    device: u16,
    allow_unverified: bool,
    firmware: &Result<LoadedPack, crate::firmware_pack::Error>,
) -> Result<Option<u64>, i32> {
    const GTX_1070: u16 = 0x1b81;
    const TESLA_P40: u16 = 0x1b38;
    // Quadro P400 (GP107GL): never POSTed by the system BIOS when it is not the boot display.
    const QUADRO_P400: u16 = 0x1cb3;
    if vbios_devinit::is_gtx_1080(device) {
        return Ok(None);
    }
    let verified_device = PascalDevinitChip::is_verified_device(device);
    if !allow_unverified && !verified_device {
        return Ok(None);
    }
    let progress = guard.devinit_progress().get();
    let mut prechecked_posted = None;
    if allow_unverified
        && !verified_device
        && matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle)
    {
        // Use PR #1788's posted-marker leg; its additional scratch-bit gate is absent here.
        match vbios_devinit::gp104_posted(guard) {
            Some(false) => prechecked_posted = Some(false),
            Some(true) | None => return Ok(None),
        }
    }
    // Bind the chip-specific Devinit preparation to the device that admitted this path:
    // refuse before programming anything when PMC_BOOT_0 cannot be read or disagrees.
    let chip = PascalDevinitChip::from_boot0(guard.read(0x0).ok()).ok_or(-5)?;
    if verified_device && !chip.matches_verified_device(device) {
        return Err(-5);
    }
    if !vbios_devinit::cold_post_admitted(device, chip, allow_unverified) {
        // #545 reports cold GTX 1080 legacy-path failures; unverified boards require opt-in.
        return Ok(None);
    }
    if progress == DevinitProgress::DmaRetained {
        return Err(-5);
    }
    if matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle) && device == GTX_1070 {
        // A firmware-initialized 1070 can already report usable memory.
        let raw = guard.read(nv_rs_core::mmu::vram::LOCAL_MEMORY_RANGE)?;
        if raw == u32::MAX || raw >> 20 == 0xbad {
            return Err(-5);
        }
        if let Some(bytes) = nv_rs_core::mmu::vram::read_vram_bytes_for_family(
            nv_rs_core::gpu::chip_arch::ArchFamily::Pascal,
            |_| Some(raw),
        ) {
            reconcile_gp104_bus(guard)?;
            return Ok(Some(bytes));
        }
    }
    let posted = match prechecked_posted.or_else(|| vbios_devinit::gp104_posted(guard)) {
        Some(posted) => posted,
        // Preserve the plain geometry probe on untouched P400 and P40 boards when
        // the completion marker is unreadable. Only a clear marker starts cold POST.
        None if matches!(device, QUADRO_P400 | TESLA_P40)
            && matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle) =>
        {
            return Ok(None);
        }
        None => return Err(-5),
    };
    if !posted || progress == DevinitProgress::LaunchIncomplete {
        let firmware = firmware.as_ref().map_err(|e| match e {
            crate::firmware_pack::Error::Request(status) => *status,
            crate::firmware_pack::Error::Format(_) => -22,
        })?;
        let prom = capture_gp104_prom(guard)?;
        gp104_cold_post(guard, firmware, &prom, chip)?;
    } else {
        // The POST marker is already complete: refresh the baseline even when
        // the earlier cold POST failed in bus completion and this call only
        // reconciles the bus. Existing recovery records keep their own flag.
        guard.record_gp104_devinit_posted(true);
        reconcile_gp104_bus(guard)?;
    }
    vbios_devinit::gp104_posted_vram_bytes(guard)
        .map(Some)
        .ok_or(-5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn pmu_cpuctl_halt_requires_valid_read_and_halted_bit() {
        assert!(flcn::cpuctl_is_halted(flcn::CPUCTL_HALTED));
        assert!(!flcn::cpuctl_is_halted(0));
        assert!(!flcn::cpuctl_is_halted(u32::MAX));
        assert!(!flcn::cpuctl_is_halted(0xbad0_0000 | flcn::CPUCTL_HALTED));
    }

    struct Registers(BTreeMap<u32, u32>);

    impl RegisterIo for Registers {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.0.get(&offset).unwrap_or(&0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.0.insert(offset, value);
            Ok(())
        }
    }

    #[test]
    fn cold_post_gate_requires_clear_scratch0_and_unposted_word() {
        assert!(cold_post_needed(Ok(0), Ok(0)));
        assert!(cold_post_needed(Ok(0x1580), Ok(0x10)));
        assert!(!cold_post_needed(Ok(1), Ok(0)));
        assert!(!cold_post_needed(Ok(u32::MAX), Ok(0)));
        assert!(!cold_post_needed(Err(-5), Ok(0)));
        assert!(!cold_post_needed(Ok(0), Err(-5)));
        assert!(!cold_post_needed(Ok(0), Ok(u32::MAX)));
        assert!(!cold_post_needed(Ok(0), Ok(0xbadf_3000)));
        assert!(!cold_post_needed(Ok(1), Ok(2)));
        assert!(!cold_post_needed(Ok(0), Ok(2)));
    }

    #[test]
    fn kernel_devinit_io_uses_vbios_scratch_accessors_for_pmu_request() {
        let mut registers = Registers(BTreeMap::from([(0x1584, 0x123)]));
        let mut io = DevinitIo {
            guard: &mut registers,
            monotonic_timeout: false,
            dma: None,
            image: None,
            vaspace_fb: None,
            pci: core::ptr::null_mut(),
        };

        let word = acr_load::Services::vbios_slot_238(&mut io, 1).unwrap();
        acr_load::Services::vbios_slot_240(&mut io, 1, word | 0x200).unwrap();

        assert_eq!(io.guard.0.get(&0x1584), Some(&0x323));
        assert_eq!(io.guard.0.get(&0x1580), None);
    }

    #[test]
    fn kernel_devinit_timeout_uses_requested_duration_and_monotonic_checks() {
        let mut registers = Registers(BTreeMap::new());
        let mut io = DevinitIo {
            guard: &mut registers,
            monotonic_timeout: false,
            dma: None,
            image: None,
            vaspace_fb: None,
            pci: core::ptr::null_mut(),
        };
        let mut clock = crate::clock::LinuxClock;
        let started = clock.monotonic_ns();
        let tick = clock.tick_resolution_ns();
        let mut deadline = flcn::Io::timeout_start(&mut io, 10_000, 0).unwrap();
        let finished = clock.monotonic_ns();

        // The deadline is read between `started` and `finished`, so bound it by that
        // interval instead of assuming the host schedules this thread promptly.
        assert!(deadline >= started + 10_000_000 + tick);
        assert!(deadline <= finished + 10_000_000 + tick);
        deadline = clock.monotonic_ns() + 1_000_000_000;
        assert_eq!(
            flcn::Io::timeout_check(&mut io, &mut deadline, 0),
            Ok(NvStatus::OK)
        );
        deadline = 0;
        assert_eq!(
            flcn::Io::timeout_check(&mut io, &mut deadline, 0),
            Ok(flcn::TIMEOUT)
        );
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn gp104_framebuffer_facts_decodes_p4_and_fails_closed_on_pri_fault() {
        let mut rom = [0u8; 32];
        nv_rs_core::le::idx::copy(
            &mut rom[0x10..0x1b],
            &[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 0],
        );
        rom[0x1b] = rom[0x10..0x1b]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b))
            .wrapping_neg();
        let mut registers = Registers(BTreeMap::from([
            (0x009a_0590, 0x0000_0004), // GDDR5 FBPA_FBIO_BROADCAST fallback
            (0x0002_243c, 4),           // max_fbios
            (0x0013_73a0, 8),           // JTAG_REGISTER
            (0x0002_1c14, 0),           // disabled_fbios
            (0x0002_1c00, 0),           // half_fbios
            (0x0012_0074, 4),           // fbp_count
            (0x0002_1d38, 0),           // disabled_fbps
            (0x0002_2438, 4),           // max_fbps
            (0x0012_006c, 8),           // LTC_COUNT
            (0x0014_0480, 0x201c_0062), // 2 slices/LTC
            (0x0014_058c, 0x0002_0080), // 128 KiB * 2 * 8 = 2 MiB L2
        ]));
        let mut io = DevinitIo::new(&mut registers);
        assert_eq!(gp104_framebuffer_facts_with(&[], &mut io), Err(-5));
        let facts = gp104_framebuffer_facts_with(&rom, &mut io).expect("Tesla P4 geometry");
        assert_eq!(facts.ram_type, 8);
        assert_eq!(facts.geometry.bus_width_bits, 256);
        assert_eq!(facts.geometry.fbp_count, 4);
        assert_eq!(facts.geometry.fbp_mask, 0xf);
        assert_eq!(facts.geometry.l2_bytes, 2 * 1024 * 1024);
        assert_eq!(facts.geometry.ltc_count, 8);
        assert_eq!(facts.geometry.lts_count, 16);

        // JTAG asserted (0x1373a0 bit 3 clear) invokes `DevinitIo::jtag_asserted` and still decodes (SD-3368).
        io.guard.0.insert(0x0013_73a0, 0);
        assert_eq!(gp104_framebuffer_facts_with(&rom, &mut io), Ok(facts));

        // PRI fault on a geometry register fails closed with -5.
        io.guard.0.insert(0x0012_006c, 0xbad0_1234);
        assert_eq!(gp104_framebuffer_facts_with(&rom, &mut io), Err(-5));
    }
}

#[cfg(test)]
#[path = "devinit_bringup_tests.rs"]
mod runtime_vram_tests;
