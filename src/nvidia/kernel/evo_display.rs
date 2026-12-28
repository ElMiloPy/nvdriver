//! Per-GPU pre-GSP EVO (`v02_01`–`v02_08`) display state: VBIOS DCB enumeration,
//! live `NV_PMGR_I2C` DDC/EDID probing, and `NV0073` (`DispCommon`) control dispatch.
//!
//! All large state (`BoardDisplayInfo` and per-output 256-byte EDID buffers) lives in
//! static BSS so every function stays well under the 1,024-byte kernel stack limit.
//! Callers hold `nv_rs_rm_api_lock` for all mutating/query entry points.

#![cfg(not(nv_rs_edu_guest))]

use core::ffi::c_void;
use core::ptr;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::chip_arch::ArchFamily;
use nv_rs_core::gpu::display::display_channels::{
    ctrl, Nv0073DfpGetInfoParams, Nv0073GetAllHeadMaskParams, Nv0073GetConnectorDataParams,
    Nv0073GetEdidV2Header, Nv0073GetNumHeadsParams, Nv0073GetSupportedDisplaysParams,
    Nv0073OrGetInfoParams, Nv0073SpecificGetTypeParams, NV_ERR_INVALID_ARGUMENT,
    NV_ERR_NOT_SUPPORTED, NV_OK,
};
use nv_rs_core::gpu::display_outputs::{
    read_prom_dcb_board_info_into, BoardDisplayInfo, MAX_BOARD_OUTPUTS,
};
use nv_rs_core::gpu::pmgr_i2c;
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::gpu::rom_dcb::DcbDeviceType;
use nv_rs_core::le;

unsafe extern "C" {
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_os_sleep_us(microseconds: u32);
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_rmapi_os_alloc_rusd(
        gpu_id: u32,
        count: u64,
        token_out: *mut u64,
        dma_out: *mut u64,
    ) -> u32;
    fn nv_rs_rmapi_os_kernel_address(token: u64) -> u64;
    fn nv_rs_rmapi_os_free_pages(token: u64);
}

const MAX_EVO_GPUS: usize = 8;
const MAX_CLIENT_DISP: usize = 32;
const MAX_EVO_MEM_OBJS: usize = 128;
const MAX_EVO_CTXDMAS: usize = 128;
const MAX_EVO_CHANNELS: usize = 16;
const EDID_BUF_BYTES: usize = 256;
const EVO_INST_MEM_PAGES: u64 = 16; // 64 KiB
const EVO_HASH_ENTRIES: usize = 512;
const EVO_HASH_WORDS: usize = EVO_HASH_ENTRIES / 64;
const EVO_CTXDMA_INST_SLOT_BASE: u16 = 0x80; // 0x1000 / 0x20 (32-byte hash-table units per _nv037460rm >> 1)

/// Bringup diagnostic note codes for EVO display initialization (`"EV"` = `0x4556`).
const NOTE_EVO_DISP_CONFIG: u32 = 0x4556_0001;
const NOTE_EVO_DISP_CONN: u32 = 0x4556_0002;
const NOTE_EVO_DISP_EDID: u32 = 0x4556_0003;
const NOTE_EVO_DISP_EDID_ERR: u32 = 0x4556_0004;
const NOTE_EVO_INST_MEM: u32 = 0x4556_0010;
const NOTE_EVO_CHAN_ALLOC: u32 = 0x4556_0011;
const NOTE_EVO_CHAN_STATE: u32 = 0x4556_0012;

/// EVO `PDISP` FE/channel registers verified from 580.178.04 REA.
const NV_PDISP_FE_INST_MEM0: u32 = 0x0061_0010;
const NV_PDISP_FE_INST_MEM1: u32 = 0x0061_0014;
/// EVO hardware/software capability registers verified from 580.178.04 REA
/// (`_nv035315rm`/`_nv035466rm`, `_nv021763rm`, `_nv056934rm`/`_nv057085rm`/`_nv057087rm`,
/// `_nv051403rm`/`_nv051416rm`, `_nv025120rm`).
const NV_PDISP_DSI_SYS_CAP: u32 = 0x0061_2004;
const NV_PDISP_DSI_DISP_CAP0: u32 = 0x0061_2008;
const NV_PDISP_DSI_DISP_CAP1: u32 = 0x0061_200c;
const NV_PDISP_DSI_SW_SYS_CAP: u32 = 0x0061_01a0;
const NV_PDISP_DSI_SW_DISP_CAP0: u32 = 0x0061_01a4;
const NV_PDISP_DSI_SW_DISP_CAP1: u32 = 0x0061_01a8;
const NV_PDISP_CAP_STRIDE: u32 = 0x0000_0800;
const NV_PDISP_HEAD_CAPB_BASE: u32 = 0x0061_6104;
const NV_PDISP_DSI_SW_HEAD_CAPB_BASE: u32 = 0x0061_01b4;
const NV_PDISP_DAC_CAP_BASE: u32 = 0x0061_a000;
const NV_PDISP_DSI_SW_DAC_CAP_BASE: u32 = 0x0061_01c0;
const NV_PDISP_SOR_CAP_BASE: u32 = 0x0061_c000;
const NV_PDISP_DSI_SW_SOR_CAP_BASE: u32 = 0x0063_01c4;
const NV_PDISP_PIOR_CAP_BASE: u32 = 0x0062_0000;
const NV_PDISP_DSI_SW_PIOR_CAP_BASE: u32 = 0x0061_01c8;
/// Pascal `v02_08` / Maxwell `INST_MEM0`: `VALID (8) | SYS_MEM_COH (3) = 0x0b` (`_nv025112rm`).
const INST_MEM0_SYS_MEM_COH_VALID: u32 = 0x0b;
const NV_PDISP_DSI_RM_INTR_MSK_AWAKEN: u32 = 0x0061_0090;
const NV_PDISP_DSI_RM_INTR_EN0_AWAKEN: u32 = 0x0061_00a0;
const NV_PDISP_DSI_RM_INTR_EN0_SV: u32 = 0x0061_00b0;
const NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE: u32 = 0x0061_00c0;
const NV_PDISP_DSI_RM_INTR_EN0_HEAD_STRIDE: u32 = 0x0800;
const NV_PDISP_DSI_RM_INTR_EN0_OR: u32 = 0x0061_00d0;
const NV_PDISP_CHNCTL_CORE: u32 = 0x0061_0490;
const NV_PDISP_CHNCTL_BASE_0: u32 = 0x0061_04a0;
const NV_PDISP_CHNCTL_CURS_0: u32 = 0x0061_0560;
const NV_PDISP_CHNCTL_STRIDE: u32 = 0x10;
/// Maxwell1 `v02_01` `PBCTL0/1/2` (`_nv023498rm`).
const NV_PDISP_PBBASE_0: u32 = 0x0061_0494;
const NV_PDISP_PBLIMIT_0: u32 = 0x0061_0498;
const NV_PDISP_PBCTL2_0: u32 = 0x0061_049c;
/// Maxwell2/Pascal `v02_05`/`v02_08` `PBCTL0/1/2` (`_nv023499rm`).
const NV_PDISP_V0205_PBBASE_0: u32 = 0x0061_1494;
const NV_PDISP_V0205_PBLIMIT_0: u32 = 0x0061_1498;
const NV_PDISP_V0205_PBCTL2_0: u32 = 0x0061_149c;
const NV_UDISP_EVO_USER_BASE: u32 = 0x0064_0000;
const NV_UDISP_EVO_USER_STRIDE: u32 = 0x0000_1000;

/// EVO display RM classes (`cl987d.h`, `cl927c.h`, `cl917a.h`).
const EVO_CLASS_CORE: u32 = 0x987d;
const EVO_CLASS_BASE: u32 = 0x927c;
const EVO_CLASS_CURSOR_IMM: u32 = 0x917a;

/// `NV_KMS_H_SYNC_PB_MEM` in `nvidia_rs_modeset.c` (allocated as DMA-coherent SYSMEM
/// despite being registered with class `0x0040`).
const NV_KMS_H_SYNC_PB_MEM: u32 = 0x0040;

/// Maxwell `NV_PMGR_HYBRID_PADCFG(aux_port)` (`0x0000_e4f8 + aux_port * 0x50`, REA `_nv026227rm`).
const MAXWELL_HYBRID_PADCFG_BASE: u32 = 0x0000_e4f8;
/// Maxwell `NV_PMGR_HYBRID_PADCTL(aux_port)` (`0x0000_e500 + aux_port * 0x50`, REA `_nv026271rm`).
const MAXWELL_HYBRID_PADCTL_BASE: u32 = 0x0000_e500;
const MAXWELL_HYBRID_PAD_MAX_PORTS: u8 = 4;

/// Pascal/Volta `NV_PMGR_HYBRID_PADCFG(aux_port)` (`0x0000_d968 + aux_port * 0x50`, REA `_nv026228rm`).
const PASCAL_HYBRID_PADCFG_BASE: u32 = 0x0000_d968;
/// Pascal/Volta `NV_PMGR_HYBRID_PADCTL(aux_port)` (`0x0000_d970 + aux_port * 0x50`, REA `_nv026272rm`).
const PASCAL_HYBRID_PADCTL_BASE: u32 = 0x0000_d970;
/// Pascal/Volta `NV_PMGR_HYBRID_SPARE(aux_port)` (`0x0000_d97c + aux_port * 0x50`,
/// REA `_nv026326rm` / `_nv026332rm` / `_nv026313rm`): bit 0 = `PAD_PWR_POWERDOWN`.
const PASCAL_HYBRID_SPARE_BASE: u32 = 0x0000_d97c;
const HYBRID_SPARE_PAD_PWR_POWERDOWN: u32 = 1 << 0;
const PASCAL_HYBRID_PAD_MAX_PORTS: u8 = 7;

const HYBRID_PADCFG_PWRDOWN: u32 = 1 << 16;
const HYBRID_PADCTL_STRIDE: u32 = 0x50;
const HYBRID_PADCTL_MODE_I2C: u32 = 1 << 0;
const HYBRID_PADCTL_AUX_INPUT_RCV: u32 = 1 << 1;
const HYBRID_PADCTL_I2C_INPUT_RCV_MASK: u32 = 0xc000;

/// Pascal/Volta `NV_PMGR_DP_AUX*` registers (`stride = 0x50`, ports `0..=6`, REA `_nv026154rm`/`_nv026138rm`).
const PASCAL_DP_AUX_DATA_OUT_BASE: u32 = 0x0000_d930;
const PASCAL_DP_AUX_DATA_IN_BASE: u32 = 0x0000_d940;
const PASCAL_DP_AUX_ADDR_BASE: u32 = 0x0000_d950;
const PASCAL_DP_AUX_CTL_BASE: u32 = 0x0000_d954;
const PASCAL_DP_AUX_STAT_BASE: u32 = 0x0000_d958;
const DP_AUX_CTL_RST: u32 = 1 << 31;
const DP_AUX_CTL_TRANSACTREQ: u32 = 1 << 16;
const DP_AUX_CTL_ADDR_ONLY: u32 = 1 << 8;
const DP_AUX_STAT_HPD_PLUGGED: u32 = 1 << 28;
const DP_AUX_STAT_ERR_MASK: u32 = 0x0f00;
const DP_AUX_REPLY_DEFER_I2C: u32 = 8;
const DP_AUX_REPLY_DEFER_AUX: u32 = 2;
const NV0073_DP_AUXCH_CTRL_SIZE: usize = 48;
const NV_ERR_GENERIC: u32 = 0xffff;
const NV_ERR_TIMEOUT: u32 = 0x65;

/// `NV0073_CTRL_CMD_DFP_ASSIGN_SOR` (`0x00731152`) parameter size (matches `nvidia_rs_modeset.c`).
const NV0073_DFP_ASSIGN_SOR_SIZE: usize = 80;
/// `NV0073_CTRL_DFP_ASSIGN_SOR_PARAMS::sorAssignList` byte offset and stride.
const DFP_ASSIGN_SOR_LIST_OFF: usize = 0x28;
const DFP_ASSIGN_SOR_ENTRY_STRIDE: usize = 8;

/// `NV0073_CTRL_CMD_SPECIFIC_GET_TYPE` return value for flat-panel/TMDS/DP outputs.
const NV0073_DISPLAY_TYPE_DFP: u32 = 2;
/// `NV0073_CTRL_SPECIFIC_OR_TYPE_SOR`.
const NV0073_OR_TYPE_SOR: u32 = 2;
/// `NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE` minimum parameter sizes (580 vs 620).
const GET_ACTIVE_MIN_SIZE: usize = 16;
const GET_ACTIVE_SIZE_620: usize = 20;

/// Minimal `RegisterIo` adapter over `nv_rs_pci_read32` / `nv_rs_pci_write32`.
struct PciRegIo {
    pci: *mut c_void,
}

impl RegisterIo for PciRegIo {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut value = 0u32;
        // SAFETY: `self.pci` is a live PCI handle captured during legacy activation and kept
        // valid while the GPU slot is active.
        let rc = unsafe { nv_rs_pci_read32(self.pci, u64::from(offset), &mut value) };
        if rc == 0 {
            Ok(value)
        } else {
            Err(nv_rs_core::rmapi::status::GENERIC)
        }
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        // SAFETY: `self.pci` is a live PCI handle captured during legacy activation.
        let rc = unsafe { nv_rs_pci_write32(self.pci, u64::from(offset), value) };
        if rc == 0 {
            Ok(())
        } else {
            Err(nv_rs_core::rmapi::status::GENERIC)
        }
    }
}

#[derive(Clone, Copy)]
struct EvoMemObj {
    active: bool,
    h_client: u32,
    h_memory: u32,
    h_class: u32,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
}

impl EvoMemObj {
    const fn empty() -> Self {
        Self {
            active: false,
            h_client: 0,
            h_memory: 0,
            h_class: 0,
            phys_addr: 0,
            size: 0,
            pte_kind: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct EvoCtxDma {
    active: bool,
    h_client: u32,
    h_ctxdma: u32,
    h_memory: u32,
    offset: u64,
    limit: u64,
    inst_slot: u16,
}

impl EvoCtxDma {
    const fn empty() -> Self {
        Self {
            active: false,
            h_client: 0,
            h_ctxdma: 0,
            h_memory: 0,
            offset: 0,
            limit: 0,
            inst_slot: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct EvoChannel {
    active: bool,
    h_client: u32,
    h_channel: u32,
    h_class: u32,
    instance: u32,
    ch_num: u8,
}

impl EvoChannel {
    const fn empty() -> Self {
        Self {
            active: false,
            h_client: 0,
            h_channel: 0,
            h_class: 0,
            instance: 0,
            ch_num: 0,
        }
    }
}

struct EvoGpuDisplay {
    valid: bool,
    gpu_id: u32,
    boot0: u32,
    pci: usize,
    board: BoardDisplayInfo,
    connected_mask: u32,
    active_mask: u32,
    hdmi_enabled_mask: u32,
    edids: [[u8; EDID_BUF_BYTES]; MAX_BOARD_OUTPUTS],
    edid_lens: [u16; MAX_BOARD_OUTPUTS],
    inst_mem_token: u64,
    inst_mem_dma: u64,
    inst_mem_cpu: usize,
    mem_objs: [EvoMemObj; MAX_EVO_MEM_OBJS],
    ctxdmas: [EvoCtxDma; MAX_EVO_CTXDMAS],
    channels: [EvoChannel; MAX_EVO_CHANNELS],
    hash_used: [u64; EVO_HASH_WORDS],
}

impl EvoGpuDisplay {
    const fn empty() -> Self {
        Self {
            valid: false,
            gpu_id: 0,
            boot0: 0,
            pci: 0,
            board: BoardDisplayInfo::empty(),
            connected_mask: 0,
            active_mask: 0,
            hdmi_enabled_mask: 0,
            edids: [[0u8; EDID_BUF_BYTES]; MAX_BOARD_OUTPUTS],
            edid_lens: [0u16; MAX_BOARD_OUTPUTS],
            inst_mem_token: 0,
            inst_mem_dma: 0,
            inst_mem_cpu: 0,
            mem_objs: [const { EvoMemObj::empty() }; MAX_EVO_MEM_OBJS],
            ctxdmas: [const { EvoCtxDma::empty() }; MAX_EVO_CTXDMAS],
            channels: [const { EvoChannel::empty() }; MAX_EVO_CHANNELS],
            hash_used: [0u64; EVO_HASH_WORDS],
        }
    }
}

#[derive(Clone, Copy)]
struct ClientDispEntry {
    active: bool,
    h_client: u32,
    h_object: u32,
    gpu_id: u32,
}

impl ClientDispEntry {
    const fn empty() -> Self {
        Self {
            active: false,
            h_client: 0,
            h_object: 0,
            gpu_id: 0,
        }
    }
}

static mut EVO_GPUS: [EvoGpuDisplay; MAX_EVO_GPUS] =
    [const { EvoGpuDisplay::empty() }; MAX_EVO_GPUS];
static mut CLIENT_DISP_GPU: [ClientDispEntry; MAX_CLIENT_DISP] =
    [const { ClientDispEntry::empty() }; MAX_CLIENT_DISP];

#[inline(always)]
fn is_pre_gsp_family(boot0: u32) -> bool {
    matches!(
        ArchFamily::from_boot0_arch((boot0 >> 20) & 0x1ff),
        Some(
            ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal | ArchFamily::Volta
        )
    )
}

#[inline(always)]
fn read_prom_word(pci: *mut c_void, off: u64) -> u32 {
    let mut val = 0xffff_ffffu32;
    // SAFETY: `pci` is a live PCI handle passed during GPU activation.
    // `read_prom_dcb_board_info_into` already includes `PROM_BASE = 0x0030_0000`.
    let rc = unsafe { nv_rs_pci_read32(pci, off, &mut val) };
    if rc == 0 {
        val
    } else {
        0xffff_ffff
    }
}

#[inline(always)]
fn delay_us(us: u32) {
    // SAFETY: `nv_rs_os_sleep_us` is safe to call from sleepable RM API context.
    unsafe { nv_rs_os_sleep_us(us) };
}

fn find_gpu_slot_index(gpu_id: u32) -> Option<usize> {
    let mut i = 0usize;
    while i < MAX_EVO_GPUS {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        if unsafe { (*ptr::addr_of!(EVO_GPUS))[i].valid && (*ptr::addr_of!(EVO_GPUS))[i].gpu_id == gpu_id }
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn alloc_gpu_slot_index(gpu_id: u32) -> Option<usize> {
    if let Some(idx) = find_gpu_slot_index(gpu_id) {
        return Some(idx);
    }
    let mut i = 0usize;
    while i < MAX_EVO_GPUS {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        if unsafe { !(*ptr::addr_of!(EVO_GPUS))[i].valid } {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Powers up (`_nv026227rm` / `_nv026228rm`) and switches a hybrid DP-AUX/I2C pad into
/// I2C (`i2c_mode = true`) or DP-AUX (`i2c_mode = false`) mode (`_nv026271rm` / `_nv026272rm`).
fn set_hybrid_pad_mode(
    io: &mut PciRegIo,
    boot0: u32,
    aux_port: u8,
    i2c_mode: bool,
) -> Result<(), NvStatus> {
    let (cfg_base, ctl_base, max_ports) = match ArchFamily::from_boot0_arch((boot0 >> 20) & 0x1ff) {
        Some(ArchFamily::Maxwell1 | ArchFamily::Maxwell2) => (
            MAXWELL_HYBRID_PADCFG_BASE,
            MAXWELL_HYBRID_PADCTL_BASE,
            MAXWELL_HYBRID_PAD_MAX_PORTS,
        ),
        Some(ArchFamily::Pascal | ArchFamily::Volta) => (
            PASCAL_HYBRID_PADCFG_BASE,
            PASCAL_HYBRID_PADCTL_BASE,
            PASCAL_HYBRID_PAD_MAX_PORTS,
        ),
        _ => return Ok(()),
    };
    if aux_port >= max_ports {
        return Ok(());
    }
    if cfg_base == PASCAL_HYBRID_PADCFG_BASE {
        let spare_reg = PASCAL_HYBRID_SPARE_BASE + u32::from(aux_port) * HYBRID_PADCTL_STRIDE;
        let spare = io.read32(spare_reg)?;
        if (spare & HYBRID_SPARE_PAD_PWR_POWERDOWN) != 0 {
            io.write32(spare_reg, spare & !HYBRID_SPARE_PAD_PWR_POWERDOWN)?;
        }
    }
    let cfg_reg = cfg_base + u32::from(aux_port) * HYBRID_PADCTL_STRIDE;
    let cfg = io.read32(cfg_reg)?;
    if (cfg & HYBRID_PADCFG_PWRDOWN) != 0 {
        io.write32(cfg_reg, cfg & !HYBRID_PADCFG_PWRDOWN)?;
        let delay_reg = io.read32(cfg_reg + 4)?;
        let wait_us = (delay_reg & 0xffff).clamp(400, 10_000);
        delay_us(wait_us);
    }
    let reg = ctl_base + u32::from(aux_port) * HYBRID_PADCTL_STRIDE;
    let v0 = io.read32(reg)?;
    if i2c_mode {
        io.write32(reg, v0 | HYBRID_PADCTL_MODE_I2C)?;
        let v1 = io.read32(reg)?;
        io.write32(
            reg,
            (v1 & !HYBRID_PADCTL_AUX_INPUT_RCV) | HYBRID_PADCTL_I2C_INPUT_RCV_MASK,
        )
    } else {
        io.write32(reg, v0 & !HYBRID_PADCTL_MODE_I2C)?;
        let v1 = io.read32(reg)?;
        io.write32(
            reg,
            (v1 & !HYBRID_PADCTL_I2C_INPUT_RCV_MASK) | HYBRID_PADCTL_AUX_INPUT_RCV,
        )
    }
}

fn is_pascal_or_volta(boot0: u32) -> bool {
    matches!(
        ArchFamily::from_boot0_arch((boot0 >> 20) & 0x1ff),
        Some(ArchFamily::Pascal | ArchFamily::Volta)
    )
}

/// Executes one bounded DP-AUX / I2C-over-AUX transaction on Pascal/Volta (`_nv026154rm` / `_nv026138rm`).
/// Returns `Ok((out_size, reply_type))` or `Err(nv_status)`.
fn pascal_dp_aux_transact(
    io: &mut PciRegIo,
    aux_port: u8,
    b_addr_only: bool,
    cmd: u32,
    addr: u32,
    data: &mut [u8; 16],
    size_in: u32,
) -> Result<(u32, u32), u32> {
    if aux_port >= PASCAL_HYBRID_PAD_MAX_PORTS || size_in >= 16 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    let off = u32::from(aux_port) * HYBRID_PADCTL_STRIDE;
    let stat_reg = PASCAL_DP_AUX_STAT_BASE + off;
    let init_stat = io.read32(stat_reg).map_err(|_| NV_ERR_GENERIC)?;
    if (init_stat & DP_AUX_STAT_HPD_PLUGGED) == 0 {
        return Err(NV_ERR_GENERIC);
    }
    let is_read = (cmd & 1) != 0;
    io.write32(PASCAL_DP_AUX_ADDR_BASE + off, addr)
        .map_err(|_| NV_ERR_GENERIC)?;
    if !is_read {
        let mut i = 0usize;
        while i < 4 {
            io.write32(
                PASCAL_DP_AUX_DATA_OUT_BASE + off + (i as u32) * 4,
                le::idx::u32(data, i * 4),
            )
            .map_err(|_| NV_ERR_GENERIC)?;
            i += 1;
        }
    }
    let ctl_reg = PASCAL_DP_AUX_CTL_BASE + off;
    let old_ctl = io.read32(ctl_reg).map_err(|_| NV_ERR_GENERIC)?;
    let ctl_base = (old_ctl & 0xffff_0f00 & !DP_AUX_CTL_ADDR_ONLY)
        | (if b_addr_only { DP_AUX_CTL_ADDR_ONLY } else { 0 })
        | ((cmd & 0xf) << 12)
        | (size_in & 0xff);
    io.write32(ctl_reg, ctl_base | DP_AUX_CTL_RST)
        .map_err(|_| NV_ERR_GENERIC)?;
    io.write32(ctl_reg, ctl_base).map_err(|_| NV_ERR_GENERIC)?;

    let mut attempt = 0u32;
    while attempt < 8 {
        io.write32(ctl_reg, ctl_base | DP_AUX_CTL_TRANSACTREQ)
            .map_err(|_| NV_ERR_GENERIC)?;
        let mut done = false;
        let mut poll = 0u32;
        while poll < 400 {
            let cur = io.read32(ctl_reg).map_err(|_| NV_ERR_GENERIC)?;
            if (cur & DP_AUX_CTL_TRANSACTREQ) == 0 {
                done = true;
                break;
            }
            delay_us(10);
            poll += 1;
        }
        if !done {
            return Err(NV_ERR_TIMEOUT);
        }
        let stat = io.read32(stat_reg).map_err(|_| NV_ERR_GENERIC)?;
        if (stat & DP_AUX_STAT_ERR_MASK) != 0 {
            let _ = io.write32(stat_reg, stat);
            return Err(NV_ERR_TIMEOUT);
        }
        let reply_type = (stat >> 16) & 0xf;
        let reply_m = stat & 0xff;
        if reply_type == DP_AUX_REPLY_DEFER_AUX || reply_type == DP_AUX_REPLY_DEFER_I2C {
            delay_us(400);
            attempt += 1;
            continue;
        }
        if reply_type == 0 {
            if is_read {
                let n = reply_m.min(size_in + 1).min(16);
                let mut i = 0usize;
                while i < 4 {
                    let w = io
                        .read32(PASCAL_DP_AUX_DATA_IN_BASE + off + (i as u32) * 4)
                        .map_err(|_| NV_ERR_GENERIC)?;
                    le::idx::put_u32(data, i * 4, w);
                    i += 1;
                }
                return Ok((n, 0));
            }
            let n = if reply_m == 0 {
                size_in + 1
            } else {
                reply_m.min(16)
            };
            return Ok((n, 0));
        }
        return Ok((reply_m, reply_type));
    }
    Err(NV_ERR_TIMEOUT)
}

/// Probes one DP/eDP output's HPD status and reads up to 256 B EDID over I2C-over-AUX (`0x50`).
fn probe_dp_output_over_aux(
    io: &mut PciRegIo,
    boot0: u32,
    aux_port: u8,
    edid_out: &mut [u8; 256],
) -> (bool, u16) {
    if !is_pascal_or_volta(boot0) || aux_port >= PASCAL_HYBRID_PAD_MAX_PORTS {
        return (false, 0);
    }
    let _ = set_hybrid_pad_mode(io, boot0, aux_port, false);
    let stat_reg = PASCAL_DP_AUX_STAT_BASE + u32::from(aux_port) * HYBRID_PADCTL_STRIDE;
    let Ok(stat) = io.read32(stat_reg) else {
        return (false, 0);
    };
    if (stat & DP_AUX_STAT_HPD_PLUGGED) == 0 {
        return (false, 0);
    }
    let mut buf = [0u8; 16];
    // Write starting EDID offset 0x00 with I2C_WR_MOT (cmd = 4).
    if !matches!(
        pascal_dp_aux_transact(io, aux_port, false, 4, 0x50, &mut buf, 0),
        Ok((_, 0))
    ) {
        return (true, 0);
    }
    let mut total = 0usize;
    let mut want = pmgr_i2c::EDID_BLOCK_BYTES;
    while total < want && total < 256 {
        let chunk = (want - total).min(16);
        let mut rbuf = [0u8; 16];
        match pascal_dp_aux_transact(io, aux_port, false, 5, 0x50, &mut rbuf, (chunk - 1) as u32) {
            Ok((n, 0)) if n > 0 => {
                let take = (n as usize).min(chunk);
                le::idx::copy(&mut edid_out[total..total + take], &rbuf[..take]);
                total += take;
                if total == pmgr_i2c::EDID_BLOCK_BYTES && edid_out[0x7e] > 0 {
                    want = 256;
                }
            }
            _ => break,
        }
    }
    let mut stop_buf = [0u8; 16];
    let _ = pascal_dp_aux_transact(io, aux_port, true, 1, 0x50, &mut stop_buf, 0);
    let edid_len = if total >= pmgr_i2c::EDID_BLOCK_BYTES {
        total as u16
    } else {
        0
    };
    (true, edid_len)
}

fn i2c_err_code(err: pmgr_i2c::I2cError) -> u32 {
    match err {
        pmgr_i2c::I2cError::InvalidPort => 1,
        pmgr_i2c::I2cError::BusError => 2,
        pmgr_i2c::I2cError::NoAck => 3,
        pmgr_i2c::I2cError::Timeout => 4,
        pmgr_i2c::I2cError::BusBusy => 5,
        pmgr_i2c::I2cError::InvalidSample => 6,
    }
}

/// Probes connected TMDS outputs in `mask` over `NV_PMGR_I2C` DDC address `0x50`.
/// Non-TMDS outputs (DP/eDP) require AUX probing and are left disconnected for now.
#[inline(never)]
fn probe_connected_tmds(slot: &mut EvoGpuDisplay, mask: u32) {
    if slot.pci == 0 {
        return;
    }
    let supported = slot.board.supported_display_mask();
    let probe_mask = mask & supported;
    let mut io = PciRegIo {
        pci: slot.pci as *mut c_void,
    };
    let count = slot.board.outputs.output_count().min(MAX_BOARD_OUTPUTS);
    let mut idx = 0usize;
    while idx < count {
        let bit = 1u32 << idx;
        if (probe_mask & bit) != 0 {
            if let Some(out) = slot.board.outputs.get(idx) {
                if out.is_tmds() {
                    if let Some(port) = slot.board.pmgr_i2c_port_for_output(idx) {
                        if pmgr_i2c::pascal_port_locked(&mut io, u32::from(port)).is_none() {
                            if let Some(aux_port) = slot.board.aux_port_for_output(idx) {
                                let _ = set_hybrid_pad_mode(&mut io, slot.boot0, aux_port, true);
                            }
                            match pmgr_i2c::i2c_read_edid(
                                &mut io,
                                u32::from(port),
                                &mut slot.edids[idx],
                                delay_us,
                            ) {
                                Ok(n) if n >= pmgr_i2c::EDID_BLOCK_BYTES => {
                                    slot.edid_lens[idx] = n as u16;
                                    slot.connected_mask |= bit;
                                    // SAFETY: `slot.pci` is live while `slot.valid` is true.
                                    unsafe {
                                        nv_rs_bringup_note(
                                            io.pci,
                                            NOTE_EVO_DISP_EDID,
                                            ((idx as u32) << 16) | (n as u32),
                                        );
                                    }
                                }
                                Ok(n) => {
                                    slot.edid_lens[idx] = 0;
                                    slot.connected_mask &= !bit;
                                    // SAFETY: `slot.pci` is live while `slot.valid` is true.
                                    unsafe {
                                        nv_rs_bringup_note(
                                            io.pci,
                                            NOTE_EVO_DISP_EDID_ERR,
                                            ((idx as u32) << 24)
                                                | ((port as u32) << 16)
                                                | 0x8000
                                                | (n as u32),
                                        );
                                    }
                                }
                                Err(err) => {
                                    slot.edid_lens[idx] = 0;
                                    slot.connected_mask &= !bit;
                                    // SAFETY: `slot.pci` is live while `slot.valid` is true.
                                    unsafe {
                                        nv_rs_bringup_note(
                                            io.pci,
                                            NOTE_EVO_DISP_EDID_ERR,
                                            ((idx as u32) << 24)
                                                | ((port as u32) << 16)
                                                | i2c_err_code(err),
                                        );
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(aux_port) = slot.board.aux_port_for_output(idx) {
                    let (plugged, edid_len) = probe_dp_output_over_aux(
                        &mut io,
                        slot.boot0,
                        aux_port,
                        &mut slot.edids[idx],
                    );
                    if plugged {
                        slot.connected_mask |= bit;
                        slot.edid_lens[idx] = edid_len;
                        if edid_len > 0 {
                            // SAFETY: `slot.pci` is live while `slot.valid` is true.
                            unsafe {
                                nv_rs_bringup_note(
                                    io.pci,
                                    NOTE_EVO_DISP_EDID,
                                    ((idx as u32) << 16) | u32::from(edid_len),
                                );
                            }
                        }
                    } else {
                        slot.connected_mask &= !bit;
                        slot.edid_lens[idx] = 0;
                    }
                }
            }
        }
        idx += 1;
    }
}

/// Parses a pre-GSP GPU's VBIOS DCB in-place and runs an initial DDC/EDID probe.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`, and `pci` must remain valid until the GPU is retired.
#[inline(never)]
pub(crate) unsafe fn configure_gpu(
    gpu_id: u32,
    pci: *mut c_void,
    boot0: u32,
    opt_display_fuse: u32,
) {
    if pci.is_null() || (opt_display_fuse & 1) != 0 || !is_pre_gsp_family(boot0) {
        return;
    }
    let Some(slot_idx) = alloc_gpu_slot_index(gpu_id) else {
        return;
    };
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    slot.valid = true;
    slot.gpu_id = gpu_id;
    slot.boot0 = boot0;
    slot.pci = pci as usize;
    slot.connected_mask = 0;
    slot.active_mask = 0;
    slot.hdmi_enabled_mask = 0;
    let mut i = 0usize;
    while i < MAX_BOARD_OUTPUTS {
        slot.edid_lens[i] = 0;
        le::idx::zero(&mut slot.edids[i]);
        i += 1;
    }
    slot.board.reset_empty();
    let parsed = read_prom_dcb_board_info_into(&mut slot.board, |off| read_prom_word(pci, off));
    let output_count = if parsed {
        slot.board.outputs.output_count() as u32
    } else {
        0
    };
    let supported = if parsed {
        slot.board.supported_display_mask()
    } else {
        0
    };
    // SAFETY: `pci` is valid for the duration of this call.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_EVO_DISP_CONFIG, (output_count << 16) | supported);
    }
    if supported != 0 {
        probe_connected_tmds(slot, supported);
    }
    // SAFETY: `pci` is valid for the duration of this call.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_EVO_DISP_CONN, slot.connected_mask);
    }
}

/// Returns `Some(true)` if `gpu_id` is a configured pre-GSP GPU with zero DCB display outputs,
/// `Some(false)` if it has physical DCB outputs, or `None` if it is not tracked here.
pub(crate) fn is_gpu_headless(gpu_id: u32) -> Option<bool> {
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &(*ptr::addr_of!(EVO_GPUS))[slot_idx] };
    Some(slot.board.outputs.is_headless())
}

/// Associates a `DispCommon` (`0x0073`) handle with its owning `gpu_id`.
pub(crate) fn register_disp_common(h_client: u32, h_object: u32, gpu_id: u32) {
    if h_client == 0 || h_object == 0 || gpu_id == 0 {
        return;
    }
    // Update existing slot if already present.
    let mut i = 0usize;
    while i < MAX_CLIENT_DISP {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let entry = unsafe { &mut (*ptr::addr_of_mut!(CLIENT_DISP_GPU))[i] };
        if entry.active && entry.h_client == h_client && entry.h_object == h_object {
            entry.gpu_id = gpu_id;
            return;
        }
        i += 1;
    }
    let mut j = 0usize;
    while j < MAX_CLIENT_DISP {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let entry = unsafe { &mut (*ptr::addr_of_mut!(CLIENT_DISP_GPU))[j] };
        if !entry.active {
            entry.active = true;
            entry.h_client = h_client;
            entry.h_object = h_object;
            entry.gpu_id = gpu_id;
            return;
        }
        j += 1;
    }
}

/// Returns `true` if `gpu_id` is an active pre-GSP GPU tracked by `evo_display` with outputs.
pub(crate) fn has_gpu(gpu_id: u32) -> bool {
    let Some(slot_idx) = find_gpu_slot_index(gpu_id) else {
        return false;
    };
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &(*ptr::addr_of!(EVO_GPUS))[slot_idx] };
    !slot.board.outputs.is_headless()
}

/// Mirrors EVO HW capability registers into the SW capability registers
/// verified from 580.178.04 REA (`_nv035315rm`/`_nv035466rm`, `_nv021763rm`,
/// `_nv056934rm`/`_nv057085rm`/`_nv057087rm`, `_nv051403rm`/`_nv051416rm`, `_nv025120rm`).
#[inline(never)]
fn init_evo_sw_caps(io: &mut PciRegIo) {
    let Ok(sys_cap) = io.read32(NV_PDISP_DSI_SYS_CAP) else {
        return;
    };
    if sys_cap == 0 || sys_cap == 0xffff_ffff {
        return;
    }
    let mut i = 0u32;
    while i < 4 {
        let stride = i * NV_PDISP_CAP_STRIDE;
        if (sys_cap & (1u32 << i)) != 0 {
            let mut j = 0u32;
            while j < 3 {
                if let Ok(v) = io.read32(NV_PDISP_HEAD_CAPB_BASE + stride + j * 4) {
                    let _ = io.write32(
                        NV_PDISP_DSI_SW_HEAD_CAPB_BASE + stride + j * 4,
                        v & 0x7fff_7fff,
                    );
                }
                j += 1;
            }
        }
        if (sys_cap & (1u32 << (4 + i))) != 0 {
            if let Ok(v) = io.read32(NV_PDISP_DAC_CAP_BASE + stride) {
                let _ = io.write32(NV_PDISP_DSI_SW_DAC_CAP_BASE + stride, v & 1);
            }
        }
        if (sys_cap & (1u32 << (8 + i))) != 0 {
            if let Ok(v) = io.read32(NV_PDISP_SOR_CAP_BASE + stride) {
                let _ = io.write32(NV_PDISP_DSI_SW_SOR_CAP_BASE + stride, v & 0x0f00_2b0f);
            }
        }
        if (sys_cap & (1u32 << (20 + i))) != 0 {
            if let Ok(v) = io.read32(NV_PDISP_PIOR_CAP_BASE + stride) {
                let _ = io.write32(NV_PDISP_DSI_SW_PIOR_CAP_BASE + stride, v & 0x0101_0008);
            }
        }
        i += 1;
    }
    let _ = io.write32(NV_PDISP_DSI_SW_SYS_CAP, sys_cap);
    if let Ok(v) = io.read32(NV_PDISP_DSI_DISP_CAP0) {
        if v != 0xffff_ffff {
            let _ = io.write32(NV_PDISP_DSI_SW_DISP_CAP0, v);
        }
    }
    if let Ok(v) = io.read32(NV_PDISP_DSI_DISP_CAP1) {
        if v != 0xffff_ffff {
            let _ = io.write32(NV_PDISP_DSI_SW_DISP_CAP1, v);
        }
    }
}

/// Allocates and programs the 64 KiB coherent EVO Display Instance Memory (`INST_MEM`)
/// per 580.178.04 REA `_nv025114rm` (Pascal/Volta) and `_nv025112rm` (Maxwell).
#[inline(never)]
unsafe fn ensure_inst_mem(slot: &mut EvoGpuDisplay) -> Result<(), u32> {
    if slot.inst_mem_cpu != 0 {
        return Ok(());
    }
    if slot.pci == 0 {
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    let mut tok = 0u64;
    let mut dma = 0u64;
    // SAFETY: caller holds `nv_rs_rm_api_lock` in sleepable context; `slot.gpu_id` is live.
    let rc = unsafe { nv_rs_rmapi_os_alloc_rusd(slot.gpu_id, EVO_INST_MEM_PAGES, &mut tok, &mut dma) };
    if rc != NV_OK || tok == 0 || dma == 0 {
        return Err(if rc != NV_OK { rc } else { NV_ERR_NOT_SUPPORTED });
    }
    if (dma & 0xffff) != 0 {
        // SAFETY: `tok` was just allocated by `nv_rs_rmapi_os_alloc_rusd`.
        unsafe { nv_rs_rmapi_os_free_pages(tok) };
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    // SAFETY: `tok` is valid and kernel-mapped by `nv_rs_rmapi_os_alloc_rusd`.
    let cpu = unsafe { nv_rs_rmapi_os_kernel_address(tok) } as usize;
    if cpu == 0 {
        // SAFETY: `tok` was just allocated by `nv_rs_rmapi_os_alloc_rusd`.
        unsafe { nv_rs_rmapi_os_free_pages(tok) };
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    let mut io = PciRegIo {
        pci: slot.pci as *mut c_void,
    };
    let dma_hi16 = ((dma >> 16) as u32) & 0x7fff_ffff;
    let family = ArchFamily::from_boot0_arch((slot.boot0 >> 20) & 0x1ff);
    let wr = if matches!(
        family,
        Some(ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal)
    ) {
        io.write32(NV_PDISP_FE_INST_MEM0, (dma_hi16 << 8) | INST_MEM0_SYS_MEM_COH_VALID)
    } else {
        io.write32(NV_PDISP_FE_INST_MEM0, INST_MEM0_SYS_MEM_COH_VALID)
            .and_then(|()| io.write32(NV_PDISP_FE_INST_MEM1, dma_hi16))
    };
    if wr.is_err() {
        // SAFETY: `tok` was just allocated by `nv_rs_rmapi_os_alloc_rusd`.
        unsafe { nv_rs_rmapi_os_free_pages(tok) };
        return Err(NV_ERR_NOT_SUPPORTED);
    }
    init_evo_sw_caps(&mut io);
    slot.inst_mem_token = tok;
    slot.inst_mem_dma = dma;
    slot.inst_mem_cpu = cpu;
    // SAFETY: `slot.pci` is live while `slot.valid` is true.
    unsafe {
        nv_rs_bringup_note(io.pci, NOTE_EVO_INST_MEM, dma_hi16);
    }
    Ok(())
}

/// Computes the EVO display hash table start bucket per 580.178.04 REA `_nv037479rm`.
#[inline(always)]
fn evo_hash_index(ch_num: u32, h_client: u32, h_ctxdma: u32) -> usize {
    let a = ((ch_num >> 4) & 1) | ((h_client >> 9) & 0x1f);
    let b = ((ch_num & 0xf) << 5) | ((h_ctxdma >> 27) & 0x1f);
    let c = h_client & 0x1ff;
    let d = (h_ctxdma ^ ((h_ctxdma >> 9) & 0x7f_ffff) ^ ((h_ctxdma >> 18) & 0x3fff)) & 0x1ff;
    ((a ^ b ^ c ^ d) & 0x1ff) as usize
}

fn find_mem_obj(slot: &EvoGpuDisplay, h_client: u32, h_memory: u32) -> Option<usize> {
    let mut i = 0usize;
    while i < MAX_EVO_MEM_OBJS {
        let m = &slot.mem_objs[i];
        if m.active && m.h_client == h_client && m.h_memory == h_memory {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_ctxdma(slot: &EvoGpuDisplay, h_client: u32, h_ctxdma: u32) -> Option<usize> {
    let mut i = 0usize;
    while i < MAX_EVO_CTXDMAS {
        let c = &slot.ctxdmas[i];
        if c.active && c.h_client == h_client && c.h_ctxdma == h_ctxdma {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_channel(slot: &EvoGpuDisplay, h_client: u32, h_channel: u32) -> Option<usize> {
    let mut i = 0usize;
    while i < MAX_EVO_CHANNELS {
        let ch = &slot.channels[i];
        if ch.active && ch.h_client == h_client && ch.h_channel == h_channel {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Registers a memory object for an EVO display GPU. Returns `None` if `gpu_id` is not an
/// active EVO GPU with physical display outputs.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn register_mem(
    gpu_id: u32,
    h_client: u32,
    h_memory: u32,
    h_class: u32,
    phys_addr: u64,
    size: u64,
    pte_kind: u32,
) -> Option<u32> {
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    if slot.board.outputs.is_headless() {
        return None;
    }
    let idx = if let Some(existing) = find_mem_obj(slot, h_client, h_memory) {
        existing
    } else {
        let mut free = None;
        let mut i = 0usize;
        while i < MAX_EVO_MEM_OBJS {
            if !slot.mem_objs[i].active {
                free = Some(i);
                break;
            }
            i += 1;
        }
        free?
    };
    slot.mem_objs[idx] = EvoMemObj {
        active: true,
        h_client,
        h_memory,
        h_class,
        phys_addr,
        size,
        pte_kind,
    };
    Some(NV_OK)
}

/// Allocates an `NV01_CONTEXT_DMA` (`0x0002`) entry in EVO `INST_MEM` per 580.178.04 REA
/// `_nv037462rm`. Returns `None` if `gpu_id` is not an active EVO GPU with display outputs.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn alloc_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_ctxdma: u32,
    h_memory: u32,
    offset: u64,
    limit: u64,
) -> Option<u32> {
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    if slot.board.outputs.is_headless() {
        return None;
    }
    // SAFETY: caller holds `nv_rs_rm_api_lock`.
    if let Err(st) = unsafe { ensure_inst_mem(slot) } {
        return Some(st);
    }
    let Some(mem_idx) = find_mem_obj(slot, h_client, h_memory) else {
        return Some(NV_ERR_INVALID_ARGUMENT);
    };
    let mem = slot.mem_objs[mem_idx];
    let idx = if let Some(existing) = find_ctxdma(slot, h_client, h_ctxdma) {
        existing
    } else {
        let mut free = None;
        let mut i = 0usize;
        while i < MAX_EVO_CTXDMAS {
            if !slot.ctxdmas[i].active {
                free = Some(i);
                break;
            }
            i += 1;
        }
        match free {
            Some(i) => i,
            None => return Some(nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0),
        }
    };
    let inst_slot = EVO_CTXDMA_INST_SLOT_BASE + idx as u16;
    let target_bits = if mem.h_class == 0x003e || h_memory == NV_KMS_H_SYNC_PB_MEM {
        3u32 // SYS_MEM_COH (_nv037462rm)
    } else {
        1u32 // VID_MEM
    };
    let base = mem.phys_addr.saturating_add(offset);
    let end = base.saturating_add(limit);
    let word0 = ((mem.pte_kind & 0xff) << 20) | 0x40 | 0x08 | target_bits;
    let word1 = (base >> 8) as u32;
    let word2 = (end >> 8) as u32;
    let entry_ptr = (slot.inst_mem_cpu + usize::from(inst_slot) * 0x20) as *mut u32;
    // SAFETY: `inst_mem_cpu` covers 64 KiB and `inst_slot` is in `0x80..0x100` (offset `0x1000..0x2000`).
    unsafe {
        ptr::write_volatile(entry_ptr.add(0), word0);
        ptr::write_volatile(entry_ptr.add(1), word1);
        ptr::write_volatile(entry_ptr.add(2), word2);
        ptr::write_volatile(entry_ptr.add(3), 0);
        ptr::write_volatile(entry_ptr.add(4), 0);
        ptr::write_volatile(entry_ptr.add(5), 0);
    }
    slot.ctxdmas[idx] = EvoCtxDma {
        active: true,
        h_client,
        h_ctxdma,
        h_memory,
        offset,
        limit,
        inst_slot,
    };
    Some(NV_OK)
}

/// Binds an `NV01_CONTEXT_DMA` into the EVO `INST_MEM` hash table per 580.178.04 REA
/// `_nv037460rm`, `_nv037479rm`, and `_nv037470rm`.
#[inline(never)]
pub(crate) unsafe fn bind_ctxdma(
    gpu_id: u32,
    h_client: u32,
    h_channel: u32,
    h_ctxdma: u32,
) -> Option<u32> {
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    if slot.board.outputs.is_headless() || slot.inst_mem_cpu == 0 {
        return None;
    }
    let Some(ch_idx) = find_channel(slot, h_client, h_channel) else {
        return Some(NV_ERR_INVALID_ARGUMENT);
    };
    let Some(ctx_idx) = find_ctxdma(slot, h_client, h_ctxdma) else {
        return Some(NV_ERR_INVALID_ARGUMENT);
    };
    let ch_num = u32::from(slot.channels[ch_idx].ch_num);
    let inst_slot = u32::from(slot.ctxdmas[ctx_idx].inst_slot);
    let start = evo_hash_index(ch_num, h_client, h_ctxdma);
    let mut probe = 0usize;
    while probe < EVO_HASH_ENTRIES {
        let entry_idx = (start + probe) & (EVO_HASH_ENTRIES - 1);
        let word_idx = entry_idx / 64;
        let bit = 1u64 << (entry_idx & 63);
        let entry_ptr = (slot.inst_mem_cpu + entry_idx * 8) as *mut u32;
        if (slot.hash_used[word_idx] & bit) != 0 {
            // SAFETY: `entry_idx < 512` so offset is within the first 4 KiB of `inst_mem_cpu`.
            let cur_h = unsafe { ptr::read_volatile(entry_ptr.add(0)) };
            // SAFETY: same bounds.
            let cur_v = unsafe { ptr::read_volatile(entry_ptr.add(1)) };
            if cur_h == h_ctxdma
                && (cur_v & 0x3fff) == (h_client & 0x3fff)
                && ((cur_v >> 27) & 0x1f) == (ch_num & 0x1f)
            {
                return Some(NV_OK);
            }
            probe += 1;
            continue;
        }
        let val = (ch_num << 27) | ((inst_slot & 0x1fff) << 14) | (h_client & 0x3fff);
        // SAFETY: `entry_idx < 512` so offset is within the first 4 KiB of `inst_mem_cpu`.
        unsafe {
            ptr::write_volatile(entry_ptr.add(0), h_ctxdma);
            ptr::write_volatile(entry_ptr.add(1), val);
        }
        slot.hash_used[word_idx] |= bit;
        return Some(NV_OK);
    }
    Some(nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0)
}

fn evo_channel_num_and_ctl(h_class: u32, instance: u32) -> Option<(u8, u32, bool)> {
    match h_class {
        EVO_CLASS_CORE if instance == 0 => Some((0, NV_PDISP_CHNCTL_CORE, true)),
        EVO_CLASS_BASE if instance < 4 => {
            Some(((1 + instance) as u8, NV_PDISP_CHNCTL_BASE_0 + instance * NV_PDISP_CHNCTL_STRIDE, true))
        }
        EVO_CLASS_CURSOR_IMM if instance < 4 => {
            Some(((17 + instance) as u8, NV_PDISP_CHNCTL_CURS_0 + instance * NV_PDISP_CHNCTL_STRIDE, false))
        }
        _ => None,
    }
}

/// Allocates and enables an EVO display channel (`0x987d`, `0x927c`, or `0x917a`) in hardware
/// per 580.178.04 REA `_nv022648rm`, `_nv023498rm`, and `_nv023114rm`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn alloc_channel(
    gpu_id: u32,
    h_client: u32,
    h_channel: u32,
    h_class: u32,
    instance: u32,
    h_object_buffer: u32,
    pb_phys_arg: u64,
) -> Option<u32> {
    let (ch_num, chnctl, is_dma) = evo_channel_num_and_ctl(h_class, instance)?;
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    if slot.board.outputs.is_headless() {
        return None;
    }
    // SAFETY: caller holds `nv_rs_rm_api_lock`.
    if let Err(st) = unsafe { ensure_inst_mem(slot) } {
        return Some(st);
    }
    let mut io = PciRegIo {
        pci: slot.pci as *mut c_void,
    };
    let awaken_bit = 1u32 << ch_num;
    let mut ch_val = 0u32;
    if is_dma {
        let mut pb_phys = pb_phys_arg;
        if pb_phys == 0 && h_object_buffer != 0 {
            if let Some(ctx_idx) = find_ctxdma(slot, h_client, h_object_buffer) {
                let ctx = slot.ctxdmas[ctx_idx];
                if let Some(mem_idx) = find_mem_obj(slot, h_client, ctx.h_memory) {
                    pb_phys = slot.mem_objs[mem_idx].phys_addr.saturating_add(ctx.offset);
                }
            }
        }
        if pb_phys == 0 {
            return Some(NV_ERR_INVALID_ARGUMENT);
        }
        let ch_off = u32::from(ch_num) * NV_PDISP_CHNCTL_STRIDE;
        let (pbbase_reg, pblimit_reg, pbctl2_reg) =
            match ArchFamily::from_boot0_arch((slot.boot0 >> 20) & 0x1ff) {
                Some(ArchFamily::Maxwell1) => {
                    (NV_PDISP_PBBASE_0, NV_PDISP_PBLIMIT_0, NV_PDISP_PBCTL2_0)
                }
                _ => (
                    NV_PDISP_V0205_PBBASE_0,
                    NV_PDISP_V0205_PBLIMIT_0,
                    NV_PDISP_V0205_PBCTL2_0,
                ),
            };
        let pbbase = (((pb_phys >> 12) as u32) << 4) | 3; // SYS_MEM_COH = 3 (_nv022648rm)
        let _ = io.write32(pbbase_reg + ch_off, pbbase);
        let _ = io.write32(pblimit_reg + ch_off, 0x0001_0000);
        let _ = io.write32(pbctl2_reg + ch_off, h_client & 0x3fff);
        let _ = io.write32(
            NV_UDISP_EVO_USER_BASE + u32::from(ch_num) * NV_UDISP_EVO_USER_STRIDE,
            0,
        );
        let enable_val = if ch_num == 0 { 0x0100_0013 } else { 0x0000_0013 };
        let _ = io.write32(chnctl, enable_val);
        let mut tries = 0u32;
        while tries < 500 {
            if let Ok(v) = io.read32(chnctl) {
                ch_val = v;
                let st = (v >> 16) & 0x1f;
                let is_idle = if ch_num == 0 {
                    st == 0x0a || st == 0x0c
                } else {
                    st == 0x03
                };
                if is_idle {
                    break;
                }
            }
            delay_us(100);
            tries += 1;
        }
    } else {
        let _ = io.write32(chnctl, 0x0000_0001);
        let mut tries = 0u32;
        while tries < 200 {
            if let Ok(v) = io.read32(chnctl) {
                ch_val = v;
                if ((v >> 16) & 0x1f) != 0 {
                    break;
                }
            }
            delay_us(100);
            tries += 1;
        }
    }
    // SAFETY: `slot.pci` is live while `slot.valid` is true.
    unsafe {
        nv_rs_bringup_note(io.pci, NOTE_EVO_CHAN_ALLOC, (u32::from(ch_num) << 24) | h_class);
        nv_rs_bringup_note(io.pci, NOTE_EVO_CHAN_STATE, ch_val);
    }
    if let Ok(msk) = io.read32(NV_PDISP_DSI_RM_INTR_MSK_AWAKEN) {
        let _ = io.write32(NV_PDISP_DSI_RM_INTR_MSK_AWAKEN, msk | awaken_bit);
    }
    if let Ok(en0) = io.read32(NV_PDISP_DSI_RM_INTR_EN0_AWAKEN) {
        let _ = io.write32(NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, en0 | awaken_bit);
    }
    if ch_num == 0 {
        let mut h = 0u32;
        while h < 4 {
            let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + h * NV_PDISP_DSI_RM_INTR_EN0_HEAD_STRIDE;
            if let Ok(v) = io.read32(reg) {
                let _ = io.write32(reg, v | 0x40);
            }
            h += 1;
        }
        if let Ok(sv) = io.read32(NV_PDISP_DSI_RM_INTR_EN0_SV) {
            let _ = io.write32(NV_PDISP_DSI_RM_INTR_EN0_SV, sv | 0x307);
        }
        if let Ok(or_en) = io.read32(NV_PDISP_DSI_RM_INTR_EN0_OR) {
            let _ = io.write32(NV_PDISP_DSI_RM_INTR_EN0_OR, or_en | 0x000f_00ff);
        }
        let _ = io.write32(0x0062_7010, 0x50);
    }
    let idx = if let Some(existing) = find_channel(slot, h_client, h_channel) {
        existing
    } else {
        let mut free = None;
        let mut i = 0usize;
        while i < MAX_EVO_CHANNELS {
            if !slot.channels[i].active {
                free = Some(i);
                break;
            }
            i += 1;
        }
        match free {
            Some(i) => i,
            None => return Some(nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES.0),
        }
    };
    slot.channels[idx] = EvoChannel {
        active: true,
        h_client,
        h_channel,
        h_class,
        instance,
        ch_num,
    };
    Some(NV_OK)
}

fn disable_channel_hw(slot: &EvoGpuDisplay, ch_num: u8, chnctl: u32) {
    if slot.pci == 0 {
        return;
    }
    let mut io = PciRegIo {
        pci: slot.pci as *mut c_void,
    };
    if let Ok(v) = io.read32(chnctl) {
        let _ = io.write32(chnctl, v & !0x3);
    }
    let mut tries = 0u32;
    while tries < 200 {
        if let Ok(v) = io.read32(chnctl) {
            if ((v >> 16) & 0x1f) == 0 {
                break;
            }
        }
        delay_us(100);
        tries += 1;
    }
    let awaken_bit = 1u32 << ch_num;
    if let Ok(msk) = io.read32(NV_PDISP_DSI_RM_INTR_MSK_AWAKEN) {
        let _ = io.write32(NV_PDISP_DSI_RM_INTR_MSK_AWAKEN, msk & !awaken_bit);
    }
    if let Ok(en0) = io.read32(NV_PDISP_DSI_RM_INTR_EN0_AWAKEN) {
        let _ = io.write32(NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, en0 & !awaken_bit);
    }
    if ch_num == 0 {
        let mut h = 0u32;
        while h < 4 {
            let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + h * NV_PDISP_DSI_RM_INTR_EN0_HEAD_STRIDE;
            if let Ok(v) = io.read32(reg) {
                let _ = io.write32(reg, v & !0x42);
            }
            h += 1;
        }
        if let Ok(sv) = io.read32(NV_PDISP_DSI_RM_INTR_EN0_SV) {
            let _ = io.write32(NV_PDISP_DSI_RM_INTR_EN0_SV, sv & !0x307);
        }
    }
}

/// Detaches and disables an EVO display channel on teardown.
#[inline(never)]
pub(crate) unsafe fn detach_channel(
    gpu_id: u32,
    h_client: u32,
    h_class: u32,
    instance: u32,
) -> Option<u32> {
    let (ch_num, chnctl, _) = evo_channel_num_and_ctl(h_class, instance)?;
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    if slot.board.outputs.is_headless() {
        return None;
    }
    disable_channel_hw(slot, ch_num, chnctl);
    let mut i = 0usize;
    while i < MAX_EVO_CHANNELS {
        let ch = &mut slot.channels[i];
        if ch.active && ch.h_client == h_client && ch.h_class == h_class && ch.instance == instance {
            *ch = EvoChannel::empty();
        }
        i += 1;
    }
    Some(NV_OK)
}

/// Clears all `DispCommon` mappings, EVO channels, context DMAs, memory objects, and hash
/// table entries owned by `h_client`.
pub(crate) fn retire_client(h_client: u32) {
    if h_client == 0 {
        return;
    }
    let mut i = 0usize;
    while i < MAX_CLIENT_DISP {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let entry = unsafe { &mut (*ptr::addr_of_mut!(CLIENT_DISP_GPU))[i] };
        if entry.active && entry.h_client == h_client {
            *entry = ClientDispEntry::empty();
        }
        i += 1;
    }
    let mut g = 0usize;
    while g < MAX_EVO_GPUS {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[g] };
        if !slot.valid {
            g += 1;
            continue;
        }
        let mut c = 0usize;
        while c < MAX_EVO_CHANNELS {
            let ch = slot.channels[c];
            if ch.active && ch.h_client == h_client {
                if let Some((ch_num, chnctl, _)) = evo_channel_num_and_ctl(ch.h_class, ch.instance) {
                    disable_channel_hw(slot, ch_num, chnctl);
                }
                slot.channels[c] = EvoChannel::empty();
            }
            c += 1;
        }
        if slot.inst_mem_cpu != 0 {
            let mut h_idx = 0usize;
            while h_idx < EVO_HASH_ENTRIES {
                let word_idx = h_idx / 64;
                let bit = 1u64 << (h_idx & 63);
                if (slot.hash_used[word_idx] & bit) != 0 {
                    let entry_ptr = (slot.inst_mem_cpu + h_idx * 8) as *mut u32;
                    // SAFETY: `h_idx < 512` is inside the first 4 KiB of `inst_mem_cpu`.
                    let cur_v = unsafe { ptr::read_volatile(entry_ptr.add(1)) };
                    if (cur_v & 0x3fff) == (h_client & 0x3fff) {
                        // SAFETY: same bounds.
                        unsafe {
                            ptr::write_volatile(entry_ptr.add(0), 0);
                            ptr::write_volatile(entry_ptr.add(1), 0);
                        }
                        slot.hash_used[word_idx] &= !bit;
                    }
                }
                h_idx += 1;
            }
        }
        let mut d = 0usize;
        while d < MAX_EVO_CTXDMAS {
            if slot.ctxdmas[d].active && slot.ctxdmas[d].h_client == h_client {
                slot.ctxdmas[d] = EvoCtxDma::empty();
            }
            d += 1;
        }
        let mut m = 0usize;
        while m < MAX_EVO_MEM_OBJS {
            if slot.mem_objs[m].active && slot.mem_objs[m].h_client == h_client {
                slot.mem_objs[m] = EvoMemObj::empty();
            }
            m += 1;
        }
        if slot.inst_mem_token != 0 {
            let mut any_live = false;
            let mut idx = 0usize;
            while idx < MAX_EVO_CHANNELS {
                if slot.channels[idx].active {
                    any_live = true;
                    break;
                }
                idx += 1;
            }
            if !any_live {
                idx = 0;
                while idx < MAX_EVO_CTXDMAS {
                    if slot.ctxdmas[idx].active {
                        any_live = true;
                        break;
                    }
                    idx += 1;
                }
            }
            if !any_live {
                if slot.pci != 0 {
                    let mut io = PciRegIo {
                        pci: slot.pci as *mut c_void,
                    };
                    let _ = io.write32(NV_PDISP_FE_INST_MEM0, 0);
                    let _ = io.write32(NV_PDISP_FE_INST_MEM1, 0);
                }
                // SAFETY: `inst_mem_token` was allocated by `nv_rs_rmapi_os_alloc_rusd` and is
                // no longer referenced by hardware or any active channel/ctxdma.
                unsafe { nv_rs_rmapi_os_free_pages(slot.inst_mem_token) };
                slot.inst_mem_token = 0;
                slot.inst_mem_dma = 0;
                slot.inst_mem_cpu = 0;
                let mut w = 0usize;
                while w < EVO_HASH_WORDS {
                    slot.hash_used[w] = 0;
                    w += 1;
                }
            }
        }
        g += 1;
    }
}

/// Returns the owning `gpu_id` for any `DispCommon` registered under `h_client`.
pub(crate) fn lookup_client_any_gpu(h_client: u32) -> Option<u32> {
    let mut i = 0usize;
    while i < MAX_CLIENT_DISP {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let entry = unsafe { (*ptr::addr_of!(CLIENT_DISP_GPU))[i] };
        if entry.active && entry.h_client == h_client {
            return Some(entry.gpu_id);
        }
        i += 1;
    }
    None
}

fn lookup_client_gpu(h_client: u32, h_object: u32) -> Option<u32> {
    let mut i = 0usize;
    while i < MAX_CLIENT_DISP {
        // SAFETY: caller holds `nv_rs_rm_api_lock`.
        let entry = unsafe { (*ptr::addr_of!(CLIENT_DISP_GPU))[i] };
        if entry.active && entry.h_client == h_client && entry.h_object == h_object {
            return Some(entry.gpu_id);
        }
        i += 1;
    }
    None
}

/// Dispatches `NV0073` (`DispCommon`) controls against the per-GPU DCB and live DDC/EDID state.
/// Returns `None` if `(h_client, h_object)` does not belong to a tracked pre-GSP GPU.
#[inline(never)]
pub(crate) fn handle_nv0073_ctrl(
    h_client: u32,
    h_object: u32,
    cmd: u32,
    params: &mut [u8],
) -> Option<u32> {
    if (cmd >> 16) != 0x0073 {
        return None;
    }
    let gpu_id = lookup_client_gpu(h_client, h_object)?;
    let slot_idx = find_gpu_slot_index(gpu_id)?;
    // SAFETY: caller holds `nv_rs_rm_api_lock` and `slot_idx < MAX_EVO_GPUS`.
    let slot = unsafe { &mut (*ptr::addr_of_mut!(EVO_GPUS))[slot_idx] };
    Some(dispatch_nv0073(slot, cmd, params))
}

fn dispatch_nv0073(slot: &mut EvoGpuDisplay, cmd: u32, params: &mut [u8]) -> u32 {
    use le::idx::{copy, put_u32, u32 as rd_u32, zero};

    let supported = slot.board.supported_display_mask();
    match cmd {
        ctrl::NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS => {
            if params.len() < core::mem::size_of::<Nv0073GetNumHeadsParams>() {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let num_heads = if slot.board.outputs.is_headless() {
                0
            } else {
                4
            };
            put_u32(params, 8, num_heads);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_DISPLAYS => {
            if params.len() < core::mem::size_of::<Nv0073GetSupportedDisplaysParams>() {
                return NV_ERR_INVALID_ARGUMENT;
            }
            if rd_u32(params, 0) != 0 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            put_u32(params, 4, supported);
            put_u32(params, 8, slot.board.ddc_display_mask());
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE => {
            if params.len() < 16 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let queried = rd_u32(params, 8);
            probe_connected_tmds(slot, queried);
            put_u32(params, 8, queried & slot.connected_mask);
            put_u32(params, 0x0c, 0);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE => {
            if params.len() < GET_ACTIVE_MIN_SIZE {
                return NV_ERR_INVALID_ARGUMENT;
            }
            put_u32(params, 0x0c, slot.active_mask);
            if params.len() >= GET_ACTIVE_SIZE_620 {
                put_u32(params, 0x10, 0);
            }
            NV_OK
        }
        0x0073_011e => {
            // NV0073_CTRL_CMD_SYSTEM_GET_BOOT_DISPLAYS
            if params.len() < 8 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            put_u32(params, 4, slot.connected_mask);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_ALL_HEAD_MASK => {
            if params.len() < core::mem::size_of::<Nv0073GetAllHeadMaskParams>() {
                return NV_ERR_INVALID_ARGUMENT;
            }
            if rd_u32(params, 0) > 4 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let mask = if slot.board.outputs.is_headless() {
                0
            } else {
                0x0f
            };
            put_u32(params, 4, mask);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_TYPE => {
            if params.len() < core::mem::size_of::<Nv0073SpecificGetTypeParams>() {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let display_id = rd_u32(params, 4);
            if Nv0073GetEdidV2Header::validate_single_display_id(display_id).is_err()
                || (supported & display_id) == 0
            {
                put_u32(params, 8, 0);
                return NV_ERR_INVALID_ARGUMENT;
            }
            put_u32(params, 8, NV0073_DISPLAY_TYPE_DFP);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 => {
            let hdr_sz = core::mem::size_of::<Nv0073GetEdidV2Header>();
            if params.len() < hdr_sz {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let display_id = rd_u32(params, 4);
            let Some((idx, _)) = slot.board.output_for_dpy_id(display_id) else {
                put_u32(params, 8, 0);
                return NV_ERR_INVALID_ARGUMENT;
            };
            let len = usize::from(slot.edid_lens[idx]);
            if (slot.connected_mask & display_id) == 0 || len == 0 {
                put_u32(params, 8, 0);
                return NV_ERR_NOT_SUPPORTED;
            }
            let copy_len = len.min(params.len().saturating_sub(hdr_sz));
            copy(&mut params[hdr_sz..hdr_sz + copy_len], &slot.edids[idx][..copy_len]);
            put_u32(params, 8, copy_len as u32);
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA => {
            let sz = core::mem::size_of::<Nv0073GetConnectorDataParams>();
            if params.len() < sz {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let sub_device = rd_u32(params, 0);
            let display_id = rd_u32(params, 4);
            zero(&mut params[..sz]);
            put_u32(params, 0, sub_device);
            put_u32(params, 4, display_id);
            let Some((_, out)) = slot.board.output_for_dpy_id(display_id) else {
                return NV_OK;
            };
            let Some(conn) = out.connector else {
                return NV_OK;
            };
            put_u32(params, 0x10, 1); // count
            put_u32(params, 0x14, u32::from(out.entry.connector_index));
            put_u32(params, 0x18, u32::from(conn.connector_type));
            put_u32(params, 0x1c, u32::from(conn.location));
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO => {
            let sz = core::mem::size_of::<Nv0073OrGetInfoParams>();
            if params.len() < sz {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let sub_device = rd_u32(params, 0);
            let display_id = rd_u32(params, 4);
            let Some((idx, out)) = slot.board.output_for_dpy_id(display_id) else {
                return NV_ERR_NOT_SUPPORTED;
            };
            zero(&mut params[..sz]);
            put_u32(params, 0, sub_device);
            put_u32(params, 4, display_id);
            let or_idx = if out.entry.or_mask != 0 {
                out.entry.or_mask.trailing_zeros()
            } else {
                0
            };
            put_u32(params, 0x08, or_idx);
            put_u32(params, 0x0c, NV0073_OR_TYPE_SOR);
            put_u32(params, 0x10, slot.board.or_protocol_for_output(idx));
            put_u32(params, 0x14, 3); // dither type: off
            put_u32(params, 0x18, 0xffff_ffff); // dither algo: unknown
            put_u32(params, 0x1c, 0); // location: chip
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_DFP_GET_INFO => {
            let sz = core::mem::size_of::<Nv0073DfpGetInfoParams>();
            if params.len() < sz {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let sub_device = rd_u32(params, 0);
            let display_id = rd_u32(params, 4);
            zero(&mut params[..sz]);
            put_u32(params, 0, sub_device);
            put_u32(params, 4, display_id);
            let Some((_, out)) = slot.board.output_for_dpy_id(display_id) else {
                return NV_OK;
            };
            let flags = match out.device_type() {
                Some(DcbDeviceType::Tmds) => {
                    ctrl::NV0073_CTRL_DFP_FLAGS_LANE_SINGLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_CAPABLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR422_CAPABLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR444_CAPABLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_HDMI_ALLOWED
                        | ctrl::NV0073_CTRL_DFP_FLAGS_LINK_SINGLE
                }
                Some(DcbDeviceType::Dp) => {
                    ctrl::NV0073_CTRL_DFP_FLAGS_LANE_SINGLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR422_CAPABLE
                        | ctrl::NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR444_CAPABLE
                }
                _ => 0,
            };
            put_u32(params, 8, flags);
            NV_OK
        }
        0x0073_1152 => {
            // NV0073_CTRL_CMD_DFP_ASSIGN_SOR (80 bytes, sorAssignList[4] at +0x28).
            if params.len() < NV0073_DFP_ASSIGN_SOR_SIZE {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let display_id = rd_u32(params, 4);
            let Some((_, out)) = slot.board.output_for_dpy_id(display_id) else {
                return NV_ERR_INVALID_ARGUMENT;
            };
            let sor_idx = (out.entry.or_mask.trailing_zeros() as usize).min(3);
            let off = DFP_ASSIGN_SOR_LIST_OFF + sor_idx * DFP_ASSIGN_SOR_ENTRY_STRIDE;
            put_u32(params, off, display_id);
            put_u32(params, off + 4, 1); // sorType = primary
            NV_OK
        }
        ctrl::NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE => {
            if params.len() < 9 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let display_id = rd_u32(params, 4);
            if params[8] != 0 {
                slot.hdmi_enabled_mask |= display_id;
            } else {
                slot.hdmi_enabled_mask &= !display_id;
            }
            NV_OK
        }
        0x0073_1341 => {
            // NV0073_CTRL_CMD_DP_AUXCH_CTRL (48 bytes, REA `_nv025331rm` / `_nv026154rm` / `_nv026138rm`).
            if params.len() < NV0073_DP_AUXCH_CTRL_SIZE {
                return NV_ERR_INVALID_ARGUMENT;
            }
            if slot.pci == 0 || !is_pascal_or_volta(slot.boot0) {
                return NV_ERR_NOT_SUPPORTED;
            }
            let dpy_id = rd_u32(params, 0x04);
            if dpy_id == 0 || (dpy_id & (dpy_id - 1)) != 0 {
                return NV_ERR_INVALID_ARGUMENT;
            }
            let Some((idx, _)) = slot.board.output_for_dpy_id(dpy_id) else {
                return NV_ERR_INVALID_ARGUMENT;
            };
            let Some(aux_port) = slot.board.aux_port_for_output(idx) else {
                return NV_ERR_INVALID_ARGUMENT;
            };
            let b_addr_only = params[0x08] != 0;
            let aux_cmd = rd_u32(params, 0x0c);
            let addr = rd_u32(params, 0x10);
            let size_in = rd_u32(params, 0x24);
            let mut buf = [0u8; 16];
            copy(&mut buf, &params[0x14..0x24]);
            let mut io = PciRegIo {
                pci: slot.pci as *mut c_void,
            };
            let _ = set_hybrid_pad_mode(&mut io, slot.boot0, aux_port, false);
            match pascal_dp_aux_transact(&mut io, aux_port, b_addr_only, aux_cmd, addr, &mut buf, size_in) {
                Ok((out_size, reply_type)) => {
                    copy(&mut params[0x14..0x24], &buf);
                    put_u32(params, 0x24, out_size);
                    put_u32(params, 0x28, reply_type);
                    put_u32(params, 0x2c, 0);
                    NV_OK
                }
                Err(st) => st,
            }
        }
        0x0073_0288 | 0x0073_0295 => NV_OK, // SET_OD_PACKET / SET_MONITOR_POWER
        _ => NV_ERR_NOT_SUPPORTED,
    }
}
