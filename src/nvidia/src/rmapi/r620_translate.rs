//! Byte-exact translation between R620 (`620.73.04`) userspace RM control structs
//! and R580 (`580.178.04` / `580.196.07`) GSP-RM control structs.
//!
//! When `ga10x_gsp=1` (default) boots Turing–Blackwell GPUs on R580 GSP-RM while the host
//! runs `620.x` userspace (`libcuda.so`, `nvidia-smi`), `server::r620_resized_control()`
//! accepts the R620 buffer lengths, but forwarding those buffers verbatim to R580 GSP-RM
//! causes `NV_ERR_INVALID_ARGUMENT` (`0x1f`) because R580 GSP-RM checks `paramsSize`
//! against its own 580 struct sizes.
//!
//! Every struct layout below is derived from the MIT-licensed `open-gpu-kernel-modules`
//! SDK headers at tags `580.178.04` and `620.73.04` (`[A]`), except:
//! - `0x2081_0108`, which translates the all-zero bare-metal payload (`[O]`); and
//! - `0x2080_852e`, `0x2080_a612`, and `0x2080_a618`, whose R620↔R580 layouts were verified
//!   byte-for-byte against paired live VFIO captures of stock `620.70.10` and `580.178.04`
//!   on `GA104GLM` (`[O]`).

use crate::gpu::ga10x_gsp::{copy, zero};
use crate::rmapi::status;

pub const CMD_DISP_SYSTEM_GET_ACTIVE: u32 = 0x0073_010c;
pub const CMD_DISP_SPECIFIC_HDCP_CTRL: u32 = 0x0073_0282;
pub const CMD_DISP_DFP_INIT_MUX_DATA: u32 = 0x0073_1158;
pub const CMD_DISP_DP_GET_CAPS: u32 = 0x0073_1369;
pub const CMD_DISP_IS_MODE_POSSIBLE: u32 = 0xc372_0101;
pub const CMD_GPU_GET_INFO_V2: u32 = 0x2080_0102;
pub const CMD_GPU_GET_NAME_STRING: u32 = 0x2080_0110;
pub const CMD_GPU_QUERY_ECC_STATUS: u32 = 0x2080_012f;
pub const CMD_GPU_GET_SKYLINE_INFO: u32 = 0x2080_019f;
pub const CMD_GR_GET_GLOBAL_SM_ORDER: u32 = 0x2080_121b;
pub const CMD_NVLINK_GET_STATUS: u32 = 0x2080_3002;
pub const CMD_THERM_COOLER_GET_INFO: u32 = 0x2080_852e;
pub const CMD_THERM_COOLER_GET_STATUS: u32 = 0x2080_852f;
pub const CMD_THERM_CHANNEL_GET_INFO: u32 = 0x2080_853a;
pub const CMD_THERM_CHANNEL_GET_STATUS: u32 = 0x2080_853b;
pub const CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
pub const CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const CMD_PMGR_PWR_POLICY_GET_CONTROL: u32 = 0x2080_a61a;
pub const CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630: u32 = 0x2080_a630;
pub const CMD_PMGR_PWR_POLICY_LIMIT_GET_A631: u32 = 0x2080_a631;
pub const CMD_PMGR_PWR_POLICY_LIMIT_SET_E633: u32 = 0x2080_e633;
pub const CMD_PMGR_PWR_POLICY_LIMIT_SET_E634: u32 = 0x2080_e634;
pub const CMD_BINARY_API_108: u32 = 0x2081_0108;

pub const SIZE_580_DISP_GET_ACTIVE: usize = 16;
pub const SIZE_620_DISP_GET_ACTIVE: usize = 20;

pub const SIZE_580_HDCP_CTRL: usize = 2_600;
pub const SIZE_620_HDCP_CTRL: usize = 2_608;
const HDCP_CTRL_COMMON_BYTES: usize = 2_599;

pub const SIZE_580_DISP_DP_GET_CAPS: usize = 60;
pub const SIZE_620_DISP_DP_GET_CAPS: usize = 64;
const DP_GET_CAPS_HEAD_BYTES: usize = 32;
const DP_GET_CAPS_DSC_OFFSET_580: usize = 32;
const DP_GET_CAPS_DSC_OFFSET_620: usize = 36;
const DP_GET_CAPS_DSC_BYTES: usize = 28;

pub const SIZE_580_DFP_INIT_MUX_DATA: usize = 12;
pub const SIZE_620_DFP_INIT_MUX_DATA: usize = 16;

// `NVC372_CTRL_IS_MODE_POSSIBLE_PARAMS` (`0xc372_0101`): 2,048 B in both R580 and R620.
// R620 inserted `NvBool bBiCubicScalingAllowed` at `+0x44` inside each 92-byte
// `NVC372_CTRL_IMP_HEAD`, shifting `minFrameIdle..=dscTargetBppX16` (10 B) from
// `+0x44..+0x4e` (R580) to `+0x46..+0x50` (R620) before `possibleDscSliceCountMask` (`+0x50`).
pub const SIZE_IMP: usize = 2_048;
const IMP_HEADS_OFFSET: usize = 8;
const IMP_HEAD_COUNT: usize = 8;
const IMP_HEAD_STRIDE: usize = 92;
const IMP_HEAD_PREFIX: usize = 0x44;
const IMP_HEAD_SHIFTED_580: usize = 0x44;
const IMP_HEAD_SHIFTED_620: usize = 0x46;
const IMP_HEAD_SHIFTED_LEN: usize = 10;
const IMP_HEAD_TAIL: usize = 0x50;
const IMP_WINDOWS_OFFSET: usize = 744;

pub const SIZE_580_GPU_GET_INFO_V2: usize = 564;
pub const SIZE_620_GPU_GET_INFO_V2: usize = 588;
pub const GPU_INFO_V2_MAX_580: usize = 70;
pub const GPU_INFO_V2_MAX_620: usize = 73;
/// Highest `NV2080_CTRL_GPU_INFO_INDEX_*` supported by 580.178.04 (`0x00..=0x45`, 70 items).
pub const GPU_INFO_INDEX_MAX_580: u32 = 0x45;
/// Highest `NV2080_CTRL_GPU_INFO_INDEX_*` supported by 620.73.04 (`0x00..=0x48`, 73 items).
/// The three new indices (`0x46` CPU coherent caching, `0x47` GPU coherent caching,
/// `0x48` CXL device) all report `0` (`NO`) on discrete PCIe GPUs running R580 GSP-RM.
pub const GPU_INFO_INDEX_MAX_620: u32 = 0x48;

pub const SIZE_580_GPU_GET_NAME: usize = 132;
pub const SIZE_620_GPU_GET_NAME: usize = 68;

pub const SIZE_580_GPU_ECC_STATUS: usize = 1_464;
pub const SIZE_620_GPU_ECC_STATUS: usize = 1_824;
/// 36 ECC units * 40 bytes = 1,440 bytes in 580; 45 units * 40 bytes = 1,800 bytes in 620.
const ECC_UNITS_BYTES_580: usize = 1_440;
const ECC_UNITS_BYTES_620: usize = 1_800;
const ECC_TAIL_BYTES: usize = 24;

pub const SIZE_580_SKYLINE_INFO: usize = 220;
pub const SIZE_620_SKYLINE_INFO: usize = 688;
const SKYLINE_COUNT: usize = 9;
const SKYLINE_ENTRY_580: usize = 24;
const SKYLINE_ENTRY_620: usize = 76;

pub const SIZE_580_GLOBAL_SM_ORDER: usize = 9_240;
pub const SIZE_620_GLOBAL_SM_ORDER: usize = 10_264;
const SM_ORDER_MAX_COUNT: usize = 512;
const SM_ORDER_ENTRY_580: usize = 18;
const SM_ORDER_ENTRY_620: usize = 20;
const SM_ORDER_TAIL_580: usize = 0x2400;
const SM_ORDER_TAIL_620: usize = 0x2800;
const SM_ORDER_ROUTE_OFFSET_580: usize = 0x2408;
const SM_ORDER_ROUTE_OFFSET_620: usize = 0x2808;
const SM_ORDER_ROUTE_BYTES: usize = 16;

pub const SIZE_580_NVLINK_STATUS: usize = 13_344;
pub const SIZE_620_NVLINK_STATUS: usize = 27_704;
const NVLINK_MAX_580: usize = 64;
const NVLINK_LINK_INFO_580: usize = 208;
const NVLINK_LINK_INFO_620: usize = 216;
const NVLINK_LINKS_OFFSET_580: usize = 32;
const NVLINK_LINKS_OFFSET_620: usize = 40;

pub const SIZE_580_BINAPI_108: usize = 992;
pub const SIZE_620_BINAPI_108: usize = 1_376;

pub const SIZE_580_THERM_COOLER_INFO: usize = 528;
pub const SIZE_620_THERM_COOLER_INFO: usize = 1_432;
pub const SIZE_580_THERM_COOLER_STATUS: usize = 776;
pub const SIZE_620_THERM_COOLER_STATUS: usize = 844;

pub const SIZE_580_THERM_CHANNEL_INFO: usize = 1_456;
pub const SIZE_620_THERM_CHANNEL_INFO: usize = 17_392;
const THERM_CH_SLOTS_580: usize = 32;
const THERM_CH_INFO_OFFSET_580: usize = 0x30;
const THERM_CH_INFO_OFFSET_620: usize = 0x34;
const THERM_CH_INFO_STRIDE_580: usize = 0x2c;
const THERM_CH_INFO_STRIDE_620: usize = 0x44;

pub const SIZE_580_THERM_CHANNEL_STATUS: usize = 1_832;
pub const SIZE_620_THERM_CHANNEL_STATUS: usize = 76_540;
const THERM_CH_STATUS_OFFSET: usize = 0x28;
const THERM_CH_STATUS_STRIDE_580: usize = 0x38;
const THERM_CH_STATUS_STRIDE_620: usize = 0x12c;

pub const SIZE_580_PWR_MONITOR_INFO: usize = 11_680;
pub const SIZE_620_PWR_MONITOR_INFO: usize = 54_352;
pub const SIZE_580_PWR_MONITOR_STATUS: usize = 16_916;
pub const SIZE_620_PWR_MONITOR_STATUS: usize = 79_936;
const PWR_MON_STATUS_SLOTS_580: usize = 32;
const PWR_MON_STATUS_CH_OFFSET_580: usize = 0x0c;
const PWR_MON_STATUS_CH_OFFSET_620: usize = 0x28;
const PWR_MON_STATUS_CH_STRIDE_580: usize = 0x204;
const PWR_MON_STATUS_CH_STRIDE_620: usize = 0x258;
const PWR_MON_SLOTS_580: usize = 32;
const PWR_MON_CH_OFFSET: usize = 0x1c;
const PWR_MON_CH_STRIDE_580: usize = 0x13c;
const PWR_MON_CH_STRIDE_620: usize = 0x148;
const PWR_MON_CH_REL_MASK_580: usize = 0x279c;
const PWR_MON_CH_REL_MASK_620: usize = 0xa41c;
const PWR_MON_CH_RELS_OFFSET_580: usize = 0x27a0;
const PWR_MON_CH_RELS_OFFSET_620: usize = 0xa420;
const PWR_MON_CH_REL_STRIDE: usize = 0x30;
const PWR_MON_VOLT_CORR_SLOPE_ONE: u32 = 0x1000;

pub const SIZE_580_PWR_POLICY_INFO: usize = 8_620;
pub const SIZE_620_PWR_POLICY_INFO: usize = 20_512;
const PWR_POL_SLOTS_580: usize = 32;
const PWR_POL_OFFSET_580: usize = 0x58;
const PWR_POL_OFFSET_620: usize = 0xcc;
const PWR_POL_STRIDE_580: usize = 0xe4;
const PWR_POL_STRIDE_620: usize = 0x104;
const PWR_POL_REL_MASK_580: usize = 0x1cd8;
const PWR_POL_REL_MASK_620: usize = 0x41cc;
const PWR_POL_RELS_OFFSET_580: usize = 0x1cdc;
const PWR_POL_RELS_OFFSET_620: usize = 0x41d0;
const PWR_POL_REL_STRIDE: usize = 0x24;
const PWR_POL_TAIL_OFFSET_580: usize = 0x215c;
const PWR_POL_TAIL_OFFSET_620: usize = 0x4f50;
const PWR_POL_TAIL_BYTES: usize = 0x50;

pub const SIZE_580_PWR_POLICY_CONTROL: usize = 4_432;
pub const SIZE_620_PWR_POLICY_CONTROL: usize = 13_876;
const PWR_POL_CTL_SLOTS_580: usize = 32;
const PWR_POL_CTL_OFFSET: usize = 0x14;
const PWR_POL_CTL_STRIDE_580: usize = 0x7c;
const PWR_POL_CTL_STRIDE_620: usize = 0xc4;
const PWR_POL_CTL_REL_MASK_580: usize = 0x0f94;
const PWR_POL_CTL_RELS_OFFSET_580: usize = 0x0f98;
const PWR_POL_CTL_REL_MASK_620: usize = 0x3114;
const PWR_POL_CTL_RELS_OFFSET_620: usize = 0x3118;
const PWR_POL_CTL_RELS_BYTES_580: usize = 0x180;
const PWR_POL_CTL_EXT_MASK_620: usize = 0x35d0;
const PWR_POL_CTL_EXT_REL_MASK_620: usize = 0x35f0;

// `0x2080_a630` (36 B/slot), `0x2080_a631`, `0x2080_e633`, `0x2080_e634` (12 B/slot):
// R580 BOARDOBJGRP_E32 starts entries at `+0x08` (32 slots); R620 BOARDOBJGRP_E64 starts at
// `+0x24` (`a630`/`a631`) or `+0x28` (`e633`/`e634`) for 64 slots.
pub const SIZE_580_PWR_POLICY_LIMIT_INFO_A630: usize = 1_160;
pub const SIZE_620_PWR_POLICY_LIMIT_INFO_A630: usize = 2_340;
pub const SIZE_580_PWR_POLICY_LIMIT_392: usize = 392;
pub const SIZE_620_PWR_POLICY_LIMIT_GET_A631: usize = 804;
pub const SIZE_620_PWR_POLICY_LIMIT_SET_E63X: usize = 808;
const PWR_POL_LIM_SLOTS_580: usize = 32;
const PWR_POL_LIM_ENTRIES_580: usize = 0x08;
const PWR_POL_LIM_ENTRIES_620_24: usize = 0x24;
const PWR_POL_LIM_ENTRIES_620_28: usize = 0x28;
const PWR_POL_LIM_INFO_BYTES_580: usize = PWR_POL_LIM_SLOTS_580 * 36;
const PWR_POL_LIM_CTL_BYTES_580: usize = PWR_POL_LIM_SLOTS_580 * 12;

// `NV_CHANNEL_ALLOC_PARAMS` (`NV_CHANNEL_ALLOC_PARAMS_MESSAGE_ID` `0x906f`, shared by every
// channel class), from `src/common/sdk/nvidia/inc/alloc/alloc_channel.h` (`[A]`).
pub const SIZE_580_CHANNEL_ALLOC: usize = 368;
pub const SIZE_620_CHANNEL_ALLOC: usize = 376;
/// `hVASpace` — “pointer-based VASpace” in both; R620 added `hHandleVASpace` beside it.
const CHANNEL_VASPACE: usize = 0x1c;
const CHANNEL_620_HANDLE_VASPACE: usize = 0x20;
/// `hUserdMemory[NV_MAX_SUBDEVICES]` (`NV_MAX_SUBDEVICES` is 8 in both): +0x20 in R580, +0x24 in R620.
const CHANNEL_580_USERD_HANDLES: usize = 0x20;
const CHANNEL_620_USERD_HANDLES: usize = 0x24;
/// `userdOffset[NV_MAX_SUBDEVICES]` (8-aligned): +0x40 in R580, +0x48 in R620.
const CHANNEL_580_USERD_OFFSETS: usize = 0x40;
const CHANNEL_620_USERD_OFFSETS: usize = 0x48;
const CHANNEL_USERD_OFFSETS_BYTES: usize = 64;
/// `engineType` onward: +0x80 in R580, +0x88 in R620 (everything through `tpcConfigID`).
const CHANNEL_580_TAIL: usize = 0x80;
const CHANNEL_620_TAIL: usize = 0x88;
/// `tpcConfigID` ends at +0x174 in R620; the 4 bytes of struct tail padding that follow it are not
/// data, and R580 has no such field after its own `tpcConfigID` at +0x168.
const CHANNEL_620_TAIL_END: usize = SIZE_620_CHANNEL_ALLOC - 4;
/// `cid`: +0x84 in R580, +0x8c in R620 (the one field the kernel writes back).
pub const CHANNEL_580_CID: usize = 0x84;
pub const CHANNEL_620_CID: usize = 0x8c;

/// `true` when `class` is one of the GPFIFO channel classes in `resources` whose parameter
/// block is `NV_CHANNEL_ALLOC_PARAMS` (368 bytes in R580, 376 bytes in R620).
pub const fn is_channel_alloc_class(class: u32) -> bool {
    matches!(
        class,
        0x906f
            | 0xa06f
            | 0xa16f
            | 0xb06f
            | 0xc06f
            | 0xc36f
            | 0xc46f
            | 0xc56f
            | 0xc86f
            | 0xc96f
            | 0xca6f
    )
}

/// Copies the `cid` allocated by R580 GSP-RM (`+0x84`) back into the caller's R620
/// `NV_CHANNEL_ALLOC_PARAMS` buffer (`+0x8c`), leaving all other R620 fields intact.
#[inline(never)]
pub fn channel_alloc_580_cid_to_r620(v580_reply: &[u8], r620_out: &mut [u8]) -> Result<(), u32> {
    if v580_reply.len() < CHANNEL_580_CID + 4 || r620_out.len() < CHANNEL_620_CID + 4 {
        return Err(status::INVALID_ARGUMENT.0);
    }
    wr32(r620_out, CHANNEL_620_CID, rd32(v580_reply, CHANNEL_580_CID));
    Ok(())
}

/// Translates an R620 (`620.73.04`) `NV_CHANNEL_ALLOC_PARAMS` (376 bytes) into the R580 layout the
/// whole kernel-side channel path (`gsp_route::channel`, `ga10x_objects::channel_alloc`) reads.
///
/// R620 inserted `NvHandle hHandleVASpace` directly after `hVASpace`, which shifts `hUserdMemory[]`
/// by 4 bytes and every later field (`userdOffset[]`, `engineType`, `cid`, `hObjectEccError`, the
/// four `NV_MEMORY_DESC_PARAMS` and the CC fields) by 8. Without this, an R620 caller's USERD handle
/// at +0x24 is read from +0x20 and the channel allocation is refused with `NV_ERR_INVALID_ARGUMENT`.
#[inline(never)]
pub fn channel_alloc_r620_to_580(r620_in: &[u8], v580_out: &mut [u8]) -> Result<(), u32> {
    // R620's own struct tail (`tpcConfigID` at +0x170) is not a field R580 has, so a truncated
    // 0x170-byte source still carries everything that translates.
    if r620_in.len() < CHANNEL_620_TAIL
        || r620_in.len() < CHANNEL_620_USERD_OFFSETS + CHANNEL_USERD_OFFSETS_BYTES
        || v580_out.len() < SIZE_580_CHANNEL_ALLOC
    {
        return Err(status::INVALID_ARGUMENT.0);
    }
    zero(&mut v580_out[..SIZE_580_CHANNEL_ALLOC]);
    // hObjectError .. hVASpace (+0x00..=+0x1f) keep their offsets.
    copy(
        &mut v580_out[..CHANNEL_580_USERD_HANDLES],
        &r620_in[..CHANNEL_580_USERD_HANDLES],
    );
    // R580 has one VA space field and R620 two: a caller that named only the handle-based one keeps
    // its VA space instead of being given the kernel-side one.
    if rd32(v580_out, CHANNEL_VASPACE) == 0 {
        let handle = rd32(r620_in, CHANNEL_620_HANDLE_VASPACE);
        if handle != 0 {
            wr32(v580_out, CHANNEL_VASPACE, handle);
        }
    }
    copy(
        &mut v580_out[CHANNEL_580_USERD_HANDLES..CHANNEL_580_USERD_OFFSETS],
        &r620_in[CHANNEL_620_USERD_HANDLES..CHANNEL_620_USERD_OFFSETS],
    );
    copy(
        &mut v580_out
            [CHANNEL_580_USERD_OFFSETS..CHANNEL_580_USERD_OFFSETS + CHANNEL_USERD_OFFSETS_BYTES],
        &r620_in
            [CHANNEL_620_USERD_OFFSETS..CHANNEL_620_USERD_OFFSETS + CHANNEL_USERD_OFFSETS_BYTES],
    );
    let tail_end = CHANNEL_620_TAIL_END.min(r620_in.len());
    copy(
        &mut v580_out[CHANNEL_580_TAIL..CHANNEL_580_TAIL + (tail_end - CHANNEL_620_TAIL)],
        &r620_in[CHANNEL_620_TAIL..tail_end],
    );
    Ok(())
}

pub const GR_INFO_MAX_580: usize = 58;
pub const GR_INFO_MAX_620: usize = 63;
/// Highest `NV0080_CTRL_GR_INFO_INDEX_*` supported by 580.178.04 (`0x00..=0x39`, 58 items).
pub const GR_INFO_INDEX_MAX_580: u32 = 0x39;
/// Highest `NV0080_CTRL_GR_INFO_INDEX_*` supported by 620.73.04 (`0x00..=0x3e`, 63 items).
/// Indices `0x3a..=0x3e` (`LITTER_NUM_CPC_PER_GPC`, `LITTER_HSHUB_*`, `RESERVED1`) report `0`
/// on discrete GPUs running R580 GSP-RM.
pub const GR_INFO_INDEX_MAX_620: u32 = 0x3e;
pub const SIZE_580_GR_INFO_V2: usize = 488;

/// Returns the R580 parameter buffer size when `(cmd, r620_len)` is a supported R620-sized
/// control that must be translated before forwarding to R580 GSP-RM.
pub const fn target_580_size(cmd: u32, params_len: usize) -> Option<usize> {
    match (cmd, params_len) {
        (CMD_DISP_SYSTEM_GET_ACTIVE, SIZE_620_DISP_GET_ACTIVE) => Some(SIZE_580_DISP_GET_ACTIVE),
        (CMD_DISP_SPECIFIC_HDCP_CTRL, SIZE_620_HDCP_CTRL) => Some(SIZE_580_HDCP_CTRL),
        (CMD_DISP_DFP_INIT_MUX_DATA, SIZE_620_DFP_INIT_MUX_DATA) => {
            Some(SIZE_580_DFP_INIT_MUX_DATA)
        }
        (CMD_DISP_DP_GET_CAPS, SIZE_620_DISP_DP_GET_CAPS) => Some(SIZE_580_DISP_DP_GET_CAPS),
        (CMD_GPU_GET_INFO_V2, SIZE_620_GPU_GET_INFO_V2) => Some(SIZE_580_GPU_GET_INFO_V2),
        (CMD_GPU_GET_NAME_STRING, SIZE_620_GPU_GET_NAME) => Some(SIZE_580_GPU_GET_NAME),
        (CMD_GPU_QUERY_ECC_STATUS, SIZE_620_GPU_ECC_STATUS) => Some(SIZE_580_GPU_ECC_STATUS),
        (CMD_GPU_GET_SKYLINE_INFO, SIZE_620_SKYLINE_INFO) => Some(SIZE_580_SKYLINE_INFO),
        (CMD_GR_GET_GLOBAL_SM_ORDER, SIZE_620_GLOBAL_SM_ORDER) => Some(SIZE_580_GLOBAL_SM_ORDER),
        (CMD_NVLINK_GET_STATUS, SIZE_620_NVLINK_STATUS) => Some(SIZE_580_NVLINK_STATUS),
        (CMD_THERM_COOLER_GET_INFO, SIZE_620_THERM_COOLER_INFO) => Some(SIZE_580_THERM_COOLER_INFO),
        (CMD_THERM_COOLER_GET_STATUS, SIZE_620_THERM_COOLER_STATUS) => {
            Some(SIZE_580_THERM_COOLER_STATUS)
        }
        (CMD_THERM_CHANNEL_GET_INFO, SIZE_620_THERM_CHANNEL_INFO) => {
            Some(SIZE_580_THERM_CHANNEL_INFO)
        }
        (CMD_THERM_CHANNEL_GET_STATUS, SIZE_620_THERM_CHANNEL_STATUS) => {
            Some(SIZE_580_THERM_CHANNEL_STATUS)
        }
        (CMD_PMGR_PWR_MONITOR_GET_INFO, SIZE_620_PWR_MONITOR_INFO) => {
            Some(SIZE_580_PWR_MONITOR_INFO)
        }
        (CMD_PMGR_PWR_MONITOR_GET_STATUS, SIZE_620_PWR_MONITOR_STATUS) => {
            Some(SIZE_580_PWR_MONITOR_STATUS)
        }
        (CMD_PMGR_PWR_POLICY_GET_INFO, SIZE_620_PWR_POLICY_INFO) => Some(SIZE_580_PWR_POLICY_INFO),
        (CMD_PMGR_PWR_POLICY_GET_CONTROL, SIZE_620_PWR_POLICY_CONTROL) => {
            Some(SIZE_580_PWR_POLICY_CONTROL)
        }
        (CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630, SIZE_620_PWR_POLICY_LIMIT_INFO_A630) => {
            Some(SIZE_580_PWR_POLICY_LIMIT_INFO_A630)
        }
        (CMD_PMGR_PWR_POLICY_LIMIT_GET_A631, SIZE_620_PWR_POLICY_LIMIT_GET_A631)
        | (CMD_PMGR_PWR_POLICY_LIMIT_SET_E633, SIZE_620_PWR_POLICY_LIMIT_SET_E63X)
        | (CMD_PMGR_PWR_POLICY_LIMIT_SET_E634, SIZE_620_PWR_POLICY_LIMIT_SET_E63X) => {
            Some(SIZE_580_PWR_POLICY_LIMIT_392)
        }
        (CMD_BINARY_API_108, SIZE_620_BINAPI_108) => Some(SIZE_580_BINAPI_108),
        _ => None,
    }
}

#[inline]
fn rd32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn wr32(buf: &mut [u8], off: usize, v: u32) {
    let b = v.to_le_bytes();
    buf[off] = core::hint::black_box(b[0]);
    buf[off + 1] = core::hint::black_box(b[1]);
    buf[off + 2] = core::hint::black_box(b[2]);
    buf[off + 3] = core::hint::black_box(b[3]);
}

#[inline(never)]
fn all_zero(buf: &[u8]) -> bool {
    for &b in buf {
        if b != 0 {
            return false;
        }
    }
    true
}

/// Encodes a single-RPC R620 request into an R580 request buffer (already zeroed or will
/// be zeroed here). Returns `Err(rm_status)` when the request cannot be safely mapped.
///
/// Note: `0x2080_0102` (`GPU_GET_INFO_V2`) is handled via [`gpu_info_v2_plan`] because a
/// 71–73 entry R620 request can require two 580 RPCs.
#[inline(never)]
pub fn encode_single_req(cmd: u32, r620_in: &[u8], v580_out: &mut [u8]) -> Result<(), u32> {
    zero(v580_out);
    match cmd {
        CMD_DISP_SYSTEM_GET_ACTIVE
            if r620_in.len() == SIZE_620_DISP_GET_ACTIVE
                && v580_out.len() == SIZE_580_DISP_GET_ACTIVE =>
        {
            copy(v580_out, &r620_in[..SIZE_580_DISP_GET_ACTIVE]);
            Ok(())
        }
        CMD_DISP_DFP_INIT_MUX_DATA
            if r620_in.len() == SIZE_620_DFP_INIT_MUX_DATA
                && v580_out.len() == SIZE_580_DFP_INIT_MUX_DATA =>
        {
            copy(v580_out, &r620_in[..SIZE_580_DFP_INIT_MUX_DATA]);
            Ok(())
        }
        CMD_DISP_DP_GET_CAPS
            if r620_in.len() == SIZE_620_DISP_DP_GET_CAPS
                && v580_out.len() == SIZE_580_DISP_DP_GET_CAPS =>
        {
            // Input fields: subDeviceInstance (+0) and sorIndex (+4).
            copy(&mut v580_out[..8], &r620_in[..8]);
            Ok(())
        }
        CMD_DISP_IS_MODE_POSSIBLE if r620_in.len() == SIZE_IMP && v580_out.len() == SIZE_IMP => {
            copy(
                &mut v580_out[..IMP_HEADS_OFFSET],
                &r620_in[..IMP_HEADS_OFFSET],
            );
            let mut i = 0usize;
            while i < IMP_HEAD_COUNT {
                let h = IMP_HEADS_OFFSET + i * IMP_HEAD_STRIDE;
                copy(
                    &mut v580_out[h..h + IMP_HEAD_PREFIX],
                    &r620_in[h..h + IMP_HEAD_PREFIX],
                );
                copy(
                    &mut v580_out
                        [h + IMP_HEAD_SHIFTED_580..h + IMP_HEAD_SHIFTED_580 + IMP_HEAD_SHIFTED_LEN],
                    &r620_in
                        [h + IMP_HEAD_SHIFTED_620..h + IMP_HEAD_SHIFTED_620 + IMP_HEAD_SHIFTED_LEN],
                );
                copy(
                    &mut v580_out[h + IMP_HEAD_TAIL..h + IMP_HEAD_STRIDE],
                    &r620_in[h + IMP_HEAD_TAIL..h + IMP_HEAD_STRIDE],
                );
                i += 1;
            }
            copy(
                &mut v580_out[IMP_WINDOWS_OFFSET..SIZE_IMP],
                &r620_in[IMP_WINDOWS_OFFSET..SIZE_IMP],
            );
            Ok(())
        }
        CMD_GPU_GET_NAME_STRING
            if r620_in.len() == SIZE_620_GPU_GET_NAME
                && v580_out.len() == SIZE_580_GPU_GET_NAME =>
        {
            // R620 `subdeviceCtrlCmdGpuGetNameString_IMPL` removed Unicode and always fills
            // ASCII; keep `gpuNameStringFlags = 0` (`ASCII`) in the 580 request.
            Ok(())
        }
        CMD_GPU_QUERY_ECC_STATUS
            if r620_in.len() == SIZE_620_GPU_ECC_STATUS
                && v580_out.len() == SIZE_580_GPU_ECC_STATUS =>
        {
            // Preserve tail fields (`bFatalPoisonError`, `uncorrectableError`, `flags`,
            // `grRouteInfo`: 24 bytes at +1800 in 620 -> +1440 in 580).
            copy(
                &mut v580_out[ECC_UNITS_BYTES_580..ECC_UNITS_BYTES_580 + ECC_TAIL_BYTES],
                &r620_in[ECC_UNITS_BYTES_620..ECC_UNITS_BYTES_620 + ECC_TAIL_BYTES],
            );
            Ok(())
        }
        CMD_GPU_GET_SKYLINE_INFO
            if r620_in.len() == SIZE_620_SKYLINE_INFO
                && v580_out.len() == SIZE_580_SKYLINE_INFO =>
        {
            // Output-only control.
            Ok(())
        }
        CMD_GR_GET_GLOBAL_SM_ORDER
            if r620_in.len() == SIZE_620_GLOBAL_SM_ORDER
                && v580_out.len() == SIZE_580_GLOBAL_SM_ORDER =>
        {
            // Preserve input `grRouteInfo` (16 bytes at 0x2808 in 620 -> 0x2408 in 580).
            copy(
                &mut v580_out
                    [SM_ORDER_ROUTE_OFFSET_580..SM_ORDER_ROUTE_OFFSET_580 + SM_ORDER_ROUTE_BYTES],
                &r620_in
                    [SM_ORDER_ROUTE_OFFSET_620..SM_ORDER_ROUTE_OFFSET_620 + SM_ORDER_ROUTE_BYTES],
            );
            Ok(())
        }
        CMD_NVLINK_GET_STATUS
            if r620_in.len() == SIZE_620_NVLINK_STATUS
                && v580_out.len() == SIZE_580_NVLINK_STATUS =>
        {
            // Input field `bSublinkStateInst` is at +32 in 620, +24 in 580.
            v580_out[24] = core::hint::black_box(r620_in[32]);
            Ok(())
        }
        CMD_THERM_COOLER_GET_INFO
            if r620_in.len() == SIZE_620_THERM_COOLER_INFO
                && v580_out.len() == SIZE_580_THERM_COOLER_INFO =>
        {
            if !all_zero(r620_in) {
                return Err(status::INVALID_ARGUMENT.0);
            }
            Ok(())
        }
        CMD_THERM_COOLER_GET_STATUS
            if r620_in.len() == SIZE_620_THERM_COOLER_STATUS
                && v580_out.len() == SIZE_580_THERM_COOLER_STATUS =>
        {
            Ok(())
        }
        CMD_THERM_CHANNEL_GET_INFO
            if r620_in.len() == SIZE_620_THERM_CHANNEL_INFO
                && v580_out.len() == SIZE_580_THERM_CHANNEL_INFO =>
        {
            Ok(())
        }
        CMD_THERM_CHANNEL_GET_STATUS
            if r620_in.len() == SIZE_620_THERM_CHANNEL_STATUS
                && v580_out.len() == SIZE_580_THERM_CHANNEL_STATUS =>
        {
            copy(&mut v580_out[0..0x08], &r620_in[0..0x08]);
            Ok(())
        }
        CMD_PMGR_PWR_MONITOR_GET_INFO
            if r620_in.len() == SIZE_620_PWR_MONITOR_INFO
                && v580_out.len() == SIZE_580_PWR_MONITOR_INFO =>
        {
            if !all_zero(r620_in) {
                return Err(status::INVALID_ARGUMENT.0);
            }
            Ok(())
        }
        CMD_PMGR_PWR_MONITOR_GET_STATUS
            if r620_in.len() == SIZE_620_PWR_MONITOR_STATUS
                && v580_out.len() == SIZE_580_PWR_MONITOR_STATUS =>
        {
            copy(&mut v580_out[0..0x08], &r620_in[0..0x08]);
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_GET_INFO
            if r620_in.len() == SIZE_620_PWR_POLICY_INFO
                && v580_out.len() == SIZE_580_PWR_POLICY_INFO =>
        {
            if !all_zero(r620_in) {
                return Err(status::INVALID_ARGUMENT.0);
            }
            Ok(())
        }
        CMD_DISP_SPECIFIC_HDCP_CTRL
            if r620_in.len() == SIZE_620_HDCP_CTRL && v580_out.len() == SIZE_580_HDCP_CTRL =>
        {
            copy(
                &mut v580_out[..HDCP_CTRL_COMMON_BYTES],
                &r620_in[..HDCP_CTRL_COMMON_BYTES],
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_GET_CONTROL
            if r620_in.len() == SIZE_620_PWR_POLICY_CONTROL
                && v580_out.len() == SIZE_580_PWR_POLICY_CONTROL =>
        {
            copy(&mut v580_out[0..0x10], &r620_in[0..0x10]);
            wr32(
                v580_out,
                0x10,
                rd32(r620_in, 0x10) | rd32(r620_in, PWR_POL_CTL_EXT_MASK_620),
            );
            wr32(
                v580_out,
                PWR_POL_CTL_REL_MASK_580,
                rd32(r620_in, PWR_POL_CTL_REL_MASK_620)
                    | rd32(r620_in, PWR_POL_CTL_EXT_REL_MASK_620),
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630
            if r620_in.len() == SIZE_620_PWR_POLICY_LIMIT_INFO_A630
                && v580_out.len() == SIZE_580_PWR_POLICY_LIMIT_INFO_A630 =>
        {
            copy(&mut v580_out[0..0x08], &r620_in[0..0x08]);
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_GET_A631
            if r620_in.len() == SIZE_620_PWR_POLICY_LIMIT_GET_A631
                && v580_out.len() == SIZE_580_PWR_POLICY_LIMIT_392 =>
        {
            copy(&mut v580_out[0..0x08], &r620_in[0..0x08]);
            copy(
                &mut v580_out
                    [PWR_POL_LIM_ENTRIES_580..PWR_POL_LIM_ENTRIES_580 + PWR_POL_LIM_CTL_BYTES_580],
                &r620_in[PWR_POL_LIM_ENTRIES_620_24
                    ..PWR_POL_LIM_ENTRIES_620_24 + PWR_POL_LIM_CTL_BYTES_580],
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_SET_E633 | CMD_PMGR_PWR_POLICY_LIMIT_SET_E634
            if r620_in.len() == SIZE_620_PWR_POLICY_LIMIT_SET_E63X
                && v580_out.len() == SIZE_580_PWR_POLICY_LIMIT_392 =>
        {
            copy(&mut v580_out[0..0x08], &r620_in[0..0x08]);
            copy(
                &mut v580_out
                    [PWR_POL_LIM_ENTRIES_580..PWR_POL_LIM_ENTRIES_580 + PWR_POL_LIM_CTL_BYTES_580],
                &r620_in[PWR_POL_LIM_ENTRIES_620_28
                    ..PWR_POL_LIM_ENTRIES_620_28 + PWR_POL_LIM_CTL_BYTES_580],
            );
            Ok(())
        }
        CMD_BINARY_API_108
            if r620_in.len() == SIZE_620_BINAPI_108 && v580_out.len() == SIZE_580_BINAPI_108 =>
        {
            if !all_zero(r620_in) {
                return Err(status::NOT_SUPPORTED.0);
            }
            Ok(())
        }
        _ => Err(status::INVALID_ARGUMENT.0),
    }
}

/// Decodes a successful R580 GSP-RM reply back into the caller's R620 buffer.
#[inline(never)]
pub fn decode_single_reply(cmd: u32, v580_in: &[u8], r620_out: &mut [u8]) -> Result<(), u32> {
    match cmd {
        CMD_DISP_SYSTEM_GET_ACTIVE
            if v580_in.len() == SIZE_580_DISP_GET_ACTIVE
                && r620_out.len() == SIZE_620_DISP_GET_ACTIVE =>
        {
            copy(&mut r620_out[..SIZE_580_DISP_GET_ACTIVE], v580_in);
            // Trailing `staleSorIndex` (+16..+20) does not exist in 580; clear it.
            zero(&mut r620_out[SIZE_580_DISP_GET_ACTIVE..SIZE_620_DISP_GET_ACTIVE]);
            Ok(())
        }
        CMD_DISP_DFP_INIT_MUX_DATA
            if v580_in.len() == SIZE_580_DFP_INIT_MUX_DATA
                && r620_out.len() == SIZE_620_DFP_INIT_MUX_DATA =>
        {
            copy(&mut r620_out[..SIZE_580_DFP_INIT_MUX_DATA], v580_in);
            zero(&mut r620_out[SIZE_580_DFP_INIT_MUX_DATA..SIZE_620_DFP_INIT_MUX_DATA]);
            Ok(())
        }
        CMD_DISP_DP_GET_CAPS
            if v580_in.len() == SIZE_580_DISP_DP_GET_CAPS
                && r620_out.len() == SIZE_620_DISP_DP_GET_CAPS =>
        {
            zero(r620_out);
            // Copy header + caps + booleans (+0..+32); R620 adds bIsDpTunneling* (+32..+34) + 2B pad before DSC (+36).
            copy(
                &mut r620_out[..DP_GET_CAPS_HEAD_BYTES],
                &v580_in[..DP_GET_CAPS_HEAD_BYTES],
            );
            copy(
                &mut r620_out[DP_GET_CAPS_DSC_OFFSET_620
                    ..DP_GET_CAPS_DSC_OFFSET_620 + DP_GET_CAPS_DSC_BYTES],
                &v580_in[DP_GET_CAPS_DSC_OFFSET_580
                    ..DP_GET_CAPS_DSC_OFFSET_580 + DP_GET_CAPS_DSC_BYTES],
            );
            Ok(())
        }
        CMD_DISP_IS_MODE_POSSIBLE if v580_in.len() == SIZE_IMP && r620_out.len() == SIZE_IMP => {
            // Keep caller's R620 `head[]` intact; outputs (`bIsPossible` at +1904 onward)
            // match bit-for-bit from `window[]` (+744) through end of struct.
            copy(
                &mut r620_out[IMP_WINDOWS_OFFSET..SIZE_IMP],
                &v580_in[IMP_WINDOWS_OFFSET..SIZE_IMP],
            );
            Ok(())
        }
        CMD_GPU_GET_NAME_STRING
            if v580_in.len() == SIZE_580_GPU_GET_NAME
                && r620_out.len() == SIZE_620_GPU_GET_NAME =>
        {
            // Keep caller's `gpuNameStringFlags` at +0..+4; copy 64-byte ASCII name.
            copy(&mut r620_out[4..SIZE_620_GPU_GET_NAME], &v580_in[4..68]);
            Ok(())
        }
        CMD_GPU_QUERY_ECC_STATUS
            if v580_in.len() == SIZE_580_GPU_ECC_STATUS
                && r620_out.len() == SIZE_620_GPU_ECC_STATUS =>
        {
            zero(r620_out);
            // Copy 36 ECC unit entries (units 36..45 stay zeroed), then the 24-byte tail.
            copy(
                &mut r620_out[..ECC_UNITS_BYTES_580],
                &v580_in[..ECC_UNITS_BYTES_580],
            );
            copy(
                &mut r620_out[ECC_UNITS_BYTES_620..ECC_UNITS_BYTES_620 + ECC_TAIL_BYTES],
                &v580_in[ECC_UNITS_BYTES_580..ECC_UNITS_BYTES_580 + ECC_TAIL_BYTES],
            );
            Ok(())
        }
        CMD_GPU_GET_SKYLINE_INFO
            if v580_in.len() == SIZE_580_SKYLINE_INFO
                && r620_out.len() == SIZE_620_SKYLINE_INFO =>
        {
            zero(r620_out);
            let mut i = 0usize;
            while i < SKYLINE_COUNT {
                let s = i * SKYLINE_ENTRY_580;
                let d = i * SKYLINE_ENTRY_620;
                // skylineVgpcSize[0..12] (indices 12..64 remain 0).
                copy(&mut r620_out[d..d + 12], &v580_in[s..s + 12]);
                // singletonVgpcMask, maxInstances, computeSizeFlag (12 bytes).
                copy(&mut r620_out[d + 64..d + 76], &v580_in[s + 12..s + 24]);
                i += 1;
            }
            // validEntries at +216 in 580 -> +684 in 620.
            copy(&mut r620_out[684..688], &v580_in[216..220]);
            Ok(())
        }
        CMD_GR_GET_GLOBAL_SM_ORDER
            if v580_in.len() == SIZE_580_GLOBAL_SM_ORDER
                && r620_out.len() == SIZE_620_GLOBAL_SM_ORDER =>
        {
            zero(r620_out);
            let mut i = 0usize;
            while i < SM_ORDER_MAX_COUNT {
                let s = i * SM_ORDER_ENTRY_580;
                let d = i * SM_ORDER_ENTRY_620;
                // gpcId, localTpcId, localSmId, globalTpcId, virtualGpcId (5 * u16 = 10 B).
                copy(&mut r620_out[d..d + 10], &v580_in[s..s + 10]);
                // virtualDpcId (+10..+12) stays 0 (added in R620).
                // migratableTpcId, ugpuId, physicalCpcId, virtualTpcId (4 * u16 = 8 B).
                copy(&mut r620_out[d + 12..d + 20], &v580_in[s + 10..s + 18]);
                i += 1;
            }
            // numSm, numTpc (4 bytes) + grRouteInfo (16 bytes).
            copy(
                &mut r620_out[SM_ORDER_TAIL_620..SM_ORDER_TAIL_620 + 4],
                &v580_in[SM_ORDER_TAIL_580..SM_ORDER_TAIL_580 + 4],
            );
            copy(
                &mut r620_out
                    [SM_ORDER_ROUTE_OFFSET_620..SM_ORDER_ROUTE_OFFSET_620 + SM_ORDER_ROUTE_BYTES],
                &v580_in
                    [SM_ORDER_ROUTE_OFFSET_580..SM_ORDER_ROUTE_OFFSET_580 + SM_ORDER_ROUTE_BYTES],
            );
            Ok(())
        }
        CMD_NVLINK_GET_STATUS
            if v580_in.len() == SIZE_580_NVLINK_STATUS
                && r620_out.len() == SIZE_620_NVLINK_STATUS =>
        {
            zero(r620_out);
            // enabledLinkMask (+0..+4).
            copy(&mut r620_out[0..4], &v580_in[0..4]);
            // enabledLinks.lenMasks (+8): 620 MAX_MASK_SIZE is 2 (vs 1 in 580).
            if v580_in[8] != 0 {
                r620_out[8] = core::hint::black_box(2);
            }
            // enabledLinks.masks[0] (+16..+24); masks[1] (+24..+32) stays 0.
            copy(&mut r620_out[16..24], &v580_in[16..24]);
            // bSublinkStateInst (+24 -> +32) and bNvleModeEnabled (+25 -> +33).
            r620_out[32] = core::hint::black_box(v580_in[24]);
            r620_out[33] = core::hint::black_box(v580_in[25]);
            // bNvleSelectiveEncryptionEnabled (+34) stays 0.
            // Copy all 64 linkInfo entries; trailing nvlpwIdx (+208..+212) and links 64..128 stay 0.
            let mut i = 0usize;
            while i < NVLINK_MAX_580 {
                let s = NVLINK_LINKS_OFFSET_580 + i * NVLINK_LINK_INFO_580;
                let d = NVLINK_LINKS_OFFSET_620 + i * NVLINK_LINK_INFO_620;
                copy(
                    &mut r620_out[d..d + NVLINK_LINK_INFO_580],
                    &v580_in[s..s + NVLINK_LINK_INFO_580],
                );
                i += 1;
            }
            // Trailing enabledNvlpwMask (+27688) and bNvleModeReady (+27696) stay 0.
            Ok(())
        }
        CMD_THERM_COOLER_GET_INFO
            if v580_in.len() == SIZE_580_THERM_COOLER_INFO
                && r620_out.len() == SIZE_620_THERM_COOLER_INFO =>
        {
            if !all_zero(v580_in) {
                // Non-empty desktop cooler tables are not captured/verified in R620 layout;
                // fail closed rather than misplacing fields.
                return Err(status::INVALID_ARGUMENT.0);
            }
            zero(r620_out);
            Ok(())
        }
        CMD_THERM_COOLER_GET_STATUS
            if v580_in.len() == SIZE_580_THERM_COOLER_STATUS
                && r620_out.len() == SIZE_620_THERM_COOLER_STATUS =>
        {
            if !all_zero(v580_in) {
                return Err(status::NOT_SUPPORTED.0);
            }
            zero(r620_out);
            Ok(())
        }
        CMD_THERM_CHANNEL_GET_INFO
            if v580_in.len() == SIZE_580_THERM_CHANNEL_INFO
                && r620_out.len() == SIZE_620_THERM_CHANNEL_INFO =>
        {
            decode_therm_channel_info(v580_in, r620_out);
            Ok(())
        }
        CMD_THERM_CHANNEL_GET_STATUS
            if v580_in.len() == SIZE_580_THERM_CHANNEL_STATUS
                && r620_out.len() == SIZE_620_THERM_CHANNEL_STATUS =>
        {
            decode_therm_channel_status(v580_in, r620_out);
            Ok(())
        }
        CMD_PMGR_PWR_MONITOR_GET_INFO
            if v580_in.len() == SIZE_580_PWR_MONITOR_INFO
                && r620_out.len() == SIZE_620_PWR_MONITOR_INFO =>
        {
            decode_pwr_monitor_info(v580_in, r620_out);
            Ok(())
        }
        CMD_PMGR_PWR_MONITOR_GET_STATUS
            if v580_in.len() == SIZE_580_PWR_MONITOR_STATUS
                && r620_out.len() == SIZE_620_PWR_MONITOR_STATUS =>
        {
            decode_pwr_monitor_status(v580_in, r620_out);
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_GET_INFO
            if v580_in.len() == SIZE_580_PWR_POLICY_INFO
                && r620_out.len() == SIZE_620_PWR_POLICY_INFO =>
        {
            decode_pwr_policy_info(v580_in, r620_out);
            Ok(())
        }
        CMD_DISP_SPECIFIC_HDCP_CTRL
            if v580_in.len() == SIZE_580_HDCP_CTRL && r620_out.len() == SIZE_620_HDCP_CTRL =>
        {
            zero(r620_out);
            copy(
                &mut r620_out[..HDCP_CTRL_COMMON_BYTES],
                &v580_in[..HDCP_CTRL_COMMON_BYTES],
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_GET_CONTROL
            if v580_in.len() == SIZE_580_PWR_POLICY_CONTROL
                && r620_out.len() == SIZE_620_PWR_POLICY_CONTROL =>
        {
            decode_pwr_policy_control(v580_in, r620_out);
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630
            if v580_in.len() == SIZE_580_PWR_POLICY_LIMIT_INFO_A630
                && r620_out.len() == SIZE_620_PWR_POLICY_LIMIT_INFO_A630 =>
        {
            zero(r620_out);
            copy(&mut r620_out[0..0x08], &v580_in[0..0x08]);
            copy(
                &mut r620_out[PWR_POL_LIM_ENTRIES_620_24
                    ..PWR_POL_LIM_ENTRIES_620_24 + PWR_POL_LIM_INFO_BYTES_580],
                &v580_in
                    [PWR_POL_LIM_ENTRIES_580..PWR_POL_LIM_ENTRIES_580 + PWR_POL_LIM_INFO_BYTES_580],
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_GET_A631
            if v580_in.len() == SIZE_580_PWR_POLICY_LIMIT_392
                && r620_out.len() == SIZE_620_PWR_POLICY_LIMIT_GET_A631 =>
        {
            zero(r620_out);
            copy(&mut r620_out[0..0x08], &v580_in[0..0x08]);
            copy(
                &mut r620_out[PWR_POL_LIM_ENTRIES_620_24
                    ..PWR_POL_LIM_ENTRIES_620_24 + PWR_POL_LIM_CTL_BYTES_580],
                &v580_in
                    [PWR_POL_LIM_ENTRIES_580..PWR_POL_LIM_ENTRIES_580 + PWR_POL_LIM_CTL_BYTES_580],
            );
            Ok(())
        }
        CMD_PMGR_PWR_POLICY_LIMIT_SET_E633 | CMD_PMGR_PWR_POLICY_LIMIT_SET_E634
            if v580_in.len() == SIZE_580_PWR_POLICY_LIMIT_392
                && r620_out.len() == SIZE_620_PWR_POLICY_LIMIT_SET_E63X =>
        {
            zero(r620_out);
            copy(&mut r620_out[0..0x08], &v580_in[0..0x08]);
            copy(
                &mut r620_out[PWR_POL_LIM_ENTRIES_620_28
                    ..PWR_POL_LIM_ENTRIES_620_28 + PWR_POL_LIM_CTL_BYTES_580],
                &v580_in
                    [PWR_POL_LIM_ENTRIES_580..PWR_POL_LIM_ENTRIES_580 + PWR_POL_LIM_CTL_BYTES_580],
            );
            Ok(())
        }
        CMD_BINARY_API_108
            if v580_in.len() == SIZE_580_BINAPI_108 && r620_out.len() == SIZE_620_BINAPI_108 =>
        {
            if !all_zero(v580_in) {
                // Non-empty license table layout in R620 is not open-header verified; refuse
                // cleanly rather than corrupting unknown fields.
                return Err(status::NOT_SUPPORTED.0);
            }
            zero(r620_out);
            Ok(())
        }
        _ => Err(status::INVALID_ARGUMENT.0),
    }
}

/// Expands an R580 `0x2080_853a` (`THERM_CHANNEL_GET_INFO`, 1,456 B) reply into R620 layout (17,392 B).
#[inline(never)]
fn decode_therm_channel_info(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(&mut r620[0..0x2c], &v580[0..0x2c]);
    let mut i = 0usize;
    while i < THERM_CH_SLOTS_580 {
        let s = THERM_CH_INFO_OFFSET_580 + i * THERM_CH_INFO_STRIDE_580;
        let d = THERM_CH_INFO_OFFSET_620 + i * THERM_CH_INFO_STRIDE_620;
        copy(&mut r620[d..d + 0x20], &v580[s..s + 0x20]);
        r620[d + 0x20] = core::hint::black_box(v580[s + 0x20]);
        r620[d + 0x21] = core::hint::black_box(v580[s + 0x22]);
        copy(&mut r620[d + 0x25..d + 0x2b], &v580[s + 0x24..s + 0x2a]);
        i += 1;
    }
}

/// Expands an R580 `0x2080_853b` (`THERM_CHANNEL_GET_STATUS`, 1,832 B) reply into R620 layout (76,540 B).
#[inline(never)]
fn decode_therm_channel_status(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(
        &mut r620[..THERM_CH_STATUS_OFFSET],
        &v580[..THERM_CH_STATUS_OFFSET],
    );
    let mut i = 0usize;
    while i < THERM_CH_SLOTS_580 {
        let s = THERM_CH_STATUS_OFFSET + i * THERM_CH_STATUS_STRIDE_580;
        let d = THERM_CH_STATUS_OFFSET + i * THERM_CH_STATUS_STRIDE_620;
        copy(
            &mut r620[d..d + THERM_CH_STATUS_STRIDE_580],
            &v580[s..s + THERM_CH_STATUS_STRIDE_580],
        );
        i += 1;
    }
}

/// Expands an R580 `0x2080_a612` (`PMGR_PWR_MONITOR_GET_INFO`, 11,680 B) reply into R620 layout (54,352 B).
#[inline(never)]
fn decode_pwr_monitor_info(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(&mut r620[0x00..0x17], &v580[0x00..0x17]);
    r620[0x17] = core::hint::black_box(0xff);
    r620[0x18] = core::hint::black_box(0xff);
    r620[0x19] = core::hint::black_box(v580[0x17]);
    copy(&mut r620[0x1a..0x1c], &v580[0x18..0x1a]);

    let ch_mask = rd32(v580, 0x08);
    let total_gpu_mask = rd32(v580, 0x0c);
    let mut i = 0usize;
    while i < PWR_MON_SLOTS_580 {
        let s = PWR_MON_CH_OFFSET + i * PWR_MON_CH_STRIDE_580;
        let d = PWR_MON_CH_OFFSET + i * PWR_MON_CH_STRIDE_620;
        copy(&mut r620[d..d + 4], &v580[s..s + 4]);
        copy(&mut r620[d + 8..d + 0x24], &v580[s + 4..s + 0x20]);
        if (ch_mask & (1u32 << i)) != 0 {
            wr32(r620, d + 0x24, PWR_MON_VOLT_CORR_SLOPE_ONE);
        }
        copy(
            &mut r620[d + 0x2c..d + PWR_MON_CH_STRIDE_620],
            &v580[s + 0x20..s + PWR_MON_CH_STRIDE_580],
        );
        i += 1;
    }

    let ch_rel_mask = rd32(v580, PWR_MON_CH_REL_MASK_580);
    wr32(r620, PWR_MON_CH_REL_MASK_620, ch_rel_mask);
    copy(
        &mut r620[PWR_MON_CH_RELS_OFFSET_620
            ..PWR_MON_CH_RELS_OFFSET_620 + PWR_MON_SLOTS_580 * PWR_MON_CH_REL_STRIDE],
        &v580[PWR_MON_CH_RELS_OFFSET_580
            ..PWR_MON_CH_RELS_OFFSET_580 + PWR_MON_SLOTS_580 * PWR_MON_CH_REL_STRIDE],
    );
    wr32(r620, 0xd3f0, total_gpu_mask);
    wr32(r620, 0xd410, ch_mask);
    wr32(r620, 0xd430, ch_rel_mask);
}

/// Expands an R580 `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`, 16,916 B) reply into R620 layout (79,936 B).
#[inline(never)]
fn decode_pwr_monitor_status(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(&mut r620[0..0x08], &v580[0..0x08]);
    copy(&mut r620[0x24..0x28], &v580[0x08..0x0c]);
    let mut i = 0usize;
    while i < PWR_MON_STATUS_SLOTS_580 {
        let s = PWR_MON_STATUS_CH_OFFSET_580 + i * PWR_MON_STATUS_CH_STRIDE_580;
        let d = PWR_MON_STATUS_CH_OFFSET_620 + i * PWR_MON_STATUS_CH_STRIDE_620;
        copy(
            &mut r620[d..d + PWR_MON_STATUS_CH_STRIDE_580],
            &v580[s..s + PWR_MON_STATUS_CH_STRIDE_580],
        );
        i += 1;
    }
}

/// Expands an R580 `0x2080_a618` (`PMGR_PWR_POLICY_GET_INFO`, 8,620 B) reply into R620 layout (20,512 B).
#[inline(never)]
fn decode_pwr_policy_info(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(&mut r620[0x00..0x10], &v580[0x00..0x10]);
    copy(&mut r620[0x2c..0x30], &v580[0x10..0x14]);
    copy(&mut r620[0x98..0xc4], &v580[0x28..0x54]);
    copy(&mut r620[0xc4..0xc7], &v580[0x54..0x57]);
    r620[0xc7] = core::hint::black_box(0xff);
    r620[0xc8] = core::hint::black_box(0xff);
    r620[0xc9] = core::hint::black_box(0xff);

    let pol_mask = rd32(v580, 0x04);
    let dom_mask = rd32(v580, 0x08);
    let lim_mask = rd32(v580, 0x10);
    let mut i = 0usize;
    while i < PWR_POL_SLOTS_580 {
        let s = PWR_POL_OFFSET_580 + i * PWR_POL_STRIDE_580;
        let d = PWR_POL_OFFSET_620 + i * PWR_POL_STRIDE_620;
        copy(&mut r620[d..d + 0x20], &v580[s..s + 0x20]);
        if !all_zero(&v580[s + 0x20..s + 0x28]) {
            r620[d + 0x20] = core::hint::black_box(0x02);
            r620[d + 0x21] = core::hint::black_box(0x00);
            copy(&mut r620[d + 0x22..d + 0x2a], &v580[s + 0x20..s + 0x28]);
        }
        copy(&mut r620[d + 0x34..d + 0xe4], &v580[s + 0x28..s + 0xd8]);
        copy(&mut r620[d + 0xf8..d + 0x104], &v580[s + 0xd8..s + 0xe4]);
        i += 1;
    }

    let rel_mask = rd32(v580, PWR_POL_REL_MASK_580);
    wr32(r620, PWR_POL_REL_MASK_620, rel_mask);
    copy(
        &mut r620[PWR_POL_RELS_OFFSET_620
            ..PWR_POL_RELS_OFFSET_620 + PWR_POL_SLOTS_580 * PWR_POL_REL_STRIDE],
        &v580[PWR_POL_RELS_OFFSET_580
            ..PWR_POL_RELS_OFFSET_580 + PWR_POL_SLOTS_580 * PWR_POL_REL_STRIDE],
    );
    copy(
        &mut r620[PWR_POL_TAIL_OFFSET_620..PWR_POL_TAIL_OFFSET_620 + PWR_POL_TAIL_BYTES],
        &v580[PWR_POL_TAIL_OFFSET_580..PWR_POL_TAIL_OFFSET_580 + PWR_POL_TAIL_BYTES],
    );
    wr32(r620, 0x4fa0, pol_mask);
    wr32(r620, 0x4fc0, dom_mask);
    wr32(r620, 0x4fe0, lim_mask);
    wr32(r620, 0x5000, rel_mask);
}

/// Expands an R580 `0x2080_a61a` (`PMGR_PWR_POLICY_GET_CONTROL`, 4,432 B) reply into R620 layout (13,876 B).
#[inline(never)]
fn decode_pwr_policy_control(v580: &[u8], r620: &mut [u8]) {
    zero(r620);
    copy(&mut r620[0..0x14], &v580[0..0x14]);
    let pol_mask = rd32(v580, 0x10);
    wr32(r620, PWR_POL_CTL_EXT_MASK_620, pol_mask);
    let mut i = 0usize;
    while i < PWR_POL_CTL_SLOTS_580 {
        let s = PWR_POL_CTL_OFFSET + i * PWR_POL_CTL_STRIDE_580;
        let d = PWR_POL_CTL_OFFSET + i * PWR_POL_CTL_STRIDE_620;
        copy(
            &mut r620[d..d + PWR_POL_CTL_STRIDE_580],
            &v580[s..s + PWR_POL_CTL_STRIDE_580],
        );
        i += 1;
    }
    let rel_mask = rd32(v580, PWR_POL_CTL_REL_MASK_580);
    wr32(r620, PWR_POL_CTL_REL_MASK_620, rel_mask);
    wr32(r620, PWR_POL_CTL_EXT_REL_MASK_620, rel_mask);
    copy(
        &mut r620
            [PWR_POL_CTL_RELS_OFFSET_620..PWR_POL_CTL_RELS_OFFSET_620 + PWR_POL_CTL_RELS_BYTES_580],
        &v580
            [PWR_POL_CTL_RELS_OFFSET_580..PWR_POL_CTL_RELS_OFFSET_580 + PWR_POL_CTL_RELS_BYTES_580],
    );
}

/// Execution plan for translating a 588-byte R620 `0x2080_0102` (`GPU_GET_INFO_V2`) request
/// into 0, 1, or 2 564-byte R580 RPCs. Uses a 73-bit mask (16 bytes total) so it stays in
/// registers and never causes LLVM to emit `memcpy`/`memset`.
#[derive(Clone, Copy)]
pub struct GpuInfoV2Plan {
    /// Bit `i` (0..64) is set if R620 entry `i` has `index <= 0x45` and goes to R580 GSP-RM.
    pub forwarded_lo: u64,
    /// Bit `i - 64` (64..73) is set if R620 entry `i` has `index <= 0x45`.
    pub forwarded_hi: u16,
    pub forwarded_len: u8,
    pub total_count: u8,
}

impl GpuInfoV2Plan {
    #[inline]
    fn is_forwarded(&self, orig: usize) -> bool {
        if orig < 64 {
            (self.forwarded_lo & (1u64 << orig)) != 0
        } else {
            (self.forwarded_hi & (1u16 << (orig - 64))) != 0
        }
    }

    #[inline]
    fn mark_forwarded(&mut self, orig: usize) {
        if orig < 64 {
            self.forwarded_lo |= 1u64 << orig;
        } else {
            self.forwarded_hi |= 1u16 << (orig - 64);
        }
    }
}

/// Validates a 588-byte R620 `0x2080_0102` request and builds a [`GpuInfoV2Plan`].
#[inline(never)]
pub fn gpu_info_v2_plan(r620_in: &[u8]) -> Result<GpuInfoV2Plan, u32> {
    if r620_in.len() != SIZE_620_GPU_GET_INFO_V2 {
        return Err(status::INVALID_ARGUMENT.0);
    }
    let count = rd32(r620_in, 0) as usize;
    if count == 0 || count > GPU_INFO_V2_MAX_620 {
        return Err(status::INVALID_ARGUMENT.0);
    }
    let mut plan = GpuInfoV2Plan {
        forwarded_lo: 0,
        forwarded_hi: 0,
        forwarded_len: 0,
        total_count: count as u8,
    };
    let mut i = 0usize;
    while i < count {
        let idx = rd32(r620_in, 4 + i * 8);
        if idx > GPU_INFO_INDEX_MAX_620 {
            return Err(status::INVALID_ARGUMENT.0);
        }
        if idx <= GPU_INFO_INDEX_MAX_580 {
            plan.mark_forwarded(i);
            plan.forwarded_len += 1;
        }
        i += 1;
    }
    Ok(plan)
}

/// Packs forwarded entries `[start..end)` (at most 70 entries) into a 564-byte R580
/// `0x2080_0102` request buffer.
#[inline(never)]
pub fn gpu_info_v2_encode_batch(
    plan: &GpuInfoV2Plan,
    start: usize,
    end: usize,
    r620_in: &[u8],
    v580_out: &mut [u8],
) {
    zero(v580_out);
    let n = end.saturating_sub(start).min(GPU_INFO_V2_MAX_580);
    wr32(v580_out, 0, n as u32);
    let total = plan.total_count as usize;
    let mut seen = 0usize;
    let mut orig = 0usize;
    while orig < total {
        if plan.is_forwarded(orig) {
            if seen >= start && seen < start + n {
                let j = seen - start;
                let idx = rd32(r620_in, 4 + orig * 8);
                wr32(v580_out, 4 + j * 8, idx);
            }
            seen += 1;
        }
        orig += 1;
    }
}

/// Unpacks a 564-byte R580 `0x2080_0102` reply for forwarded entries `[start..end)` back into `r620_out`.
#[inline(never)]
pub fn gpu_info_v2_decode_batch(
    plan: &GpuInfoV2Plan,
    start: usize,
    end: usize,
    v580_in: &[u8],
    r620_out: &mut [u8],
) {
    let n = end.saturating_sub(start).min(GPU_INFO_V2_MAX_580);
    let total = plan.total_count as usize;
    let mut seen = 0usize;
    let mut orig = 0usize;
    while orig < total {
        if plan.is_forwarded(orig) {
            if seen >= start && seen < start + n {
                let j = seen - start;
                let data = rd32(v580_in, 4 + j * 8 + 4);
                wr32(r620_out, 4 + orig * 8 + 4, data);
            }
            seen += 1;
        }
        orig += 1;
    }
}

/// Fills `data = 0` (`NO`) for any R620-only indices (`0x46..=0x48`) present in `r620_out`.
#[inline(never)]
pub fn gpu_info_v2_fill_r620_only(plan: &GpuInfoV2Plan, r620_out: &mut [u8]) {
    let count = plan.total_count as usize;
    let mut i = 0usize;
    while i < count {
        let idx = rd32(r620_out, 4 + i * 8);
        if idx > GPU_INFO_INDEX_MAX_580 && idx <= GPU_INFO_INDEX_MAX_620 {
            wr32(r620_out, 4 + i * 8 + 4, 0);
        }
        i += 1;
    }
}

/// Execution plan for translating a pointer-embedded `0x2080_1201` (`GR_GET_INFO`, up to 63
/// entries in R620) into 0, 1, or 2 inline `0x2080_1228` (`GR_GET_INFO_V2`, 488 B, up to 58
/// entries in 580) RPCs. Uses a 64-bit mask (16 bytes total) to avoid `memcpy`/`memset`.
#[derive(Clone, Copy)]
pub struct GrInfoPlan {
    pub forwarded_mask: u64,
    pub forwarded_len: u8,
    pub total_count: u8,
}

/// Validates a `0x2080_1201` (`GR_GET_INFO`) nested list (up to 63 entries) and builds a [`GrInfoPlan`].
#[inline(never)]
pub fn gr_info_plan(count: usize, nested: &[u8]) -> Result<GrInfoPlan, u32> {
    if count == 0 || count > GR_INFO_MAX_620 || nested.len() < count * 8 {
        return Err(status::INVALID_ARGUMENT.0);
    }
    let mut plan = GrInfoPlan {
        forwarded_mask: 0,
        forwarded_len: 0,
        total_count: count as u8,
    };
    let mut i = 0usize;
    while i < count {
        let idx = rd32(nested, i * 8);
        if idx > GR_INFO_INDEX_MAX_620 {
            return Err(status::INVALID_ARGUMENT.0);
        }
        if idx <= GR_INFO_INDEX_MAX_580 {
            plan.forwarded_mask |= 1u64 << i;
            plan.forwarded_len += 1;
        }
        i += 1;
    }
    Ok(plan)
}

/// Packs forwarded entries `[start..end)` (at most 58) plus `grRouteInfo` into a 488-byte
/// `0x2080_1228` (`GR_GET_INFO_V2`) buffer.
#[inline(never)]
pub fn gr_info_encode_batch(
    plan: &GrInfoPlan,
    start: usize,
    end: usize,
    nested: &[u8],
    route_info: &[u8],
    v2_out: &mut [u8],
) {
    zero(v2_out);
    let n = end.saturating_sub(start).min(GR_INFO_MAX_580);
    wr32(v2_out, 0, n as u32);
    let total = plan.total_count as usize;
    let mut seen = 0usize;
    let mut orig = 0usize;
    while orig < total {
        if (plan.forwarded_mask & (1u64 << orig)) != 0 {
            if seen >= start && seen < start + n {
                let j = seen - start;
                wr32(v2_out, 4 + j * 8, rd32(nested, orig * 8));
            }
            seen += 1;
        }
        orig += 1;
    }
    copy(&mut v2_out[472..488], &route_info[..16]);
}

/// Unpacks a 488-byte `0x2080_1228` reply for `[start..end)` back into `nested`.
#[inline(never)]
pub fn gr_info_decode_batch(
    plan: &GrInfoPlan,
    start: usize,
    end: usize,
    v2_in: &[u8],
    nested: &mut [u8],
) {
    let n = end.saturating_sub(start).min(GR_INFO_MAX_580);
    let total = plan.total_count as usize;
    let mut seen = 0usize;
    let mut orig = 0usize;
    while orig < total {
        if (plan.forwarded_mask & (1u64 << orig)) != 0 {
            if seen >= start && seen < start + n {
                let j = seen - start;
                wr32(nested, orig * 8 + 4, rd32(v2_in, 4 + j * 8 + 4));
            }
            seen += 1;
        }
        orig += 1;
    }
}

/// Fills `data = 0` for R620-only `GR_GET_INFO` indices (`0x3a..=0x3e`) in `nested`.
#[inline(never)]
pub fn gr_info_fill_r620_only(plan: &GrInfoPlan, nested: &mut [u8]) {
    let total = plan.total_count as usize;
    let mut i = 0usize;
    while i < total {
        let idx = rd32(nested, i * 8);
        if idx > GR_INFO_INDEX_MAX_580 && idx <= GR_INFO_INDEX_MAX_620 {
            wr32(nested, i * 8 + 4, 0);
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    #[test]
    fn channel_alloc_shifts_handle_vaspace_and_userd_fields() {
        // Fill the 376-byte R620 struct with a distinct byte per offset so any shift shows up.
        let mut r620 = [0u8; SIZE_620_CHANNEL_ALLOC];
        for (off, b) in r620.iter_mut().enumerate() {
            *b = (off & 0xff) as u8;
        }
        wr32(&mut r620, 0x00, 0x4e4d_0001); // hObjectError (same offset in both)
        wr32(&mut r620, 0x14, 0x0020_0510); // flags
        wr32(&mut r620, CHANNEL_VASPACE, 0x0000_0000); // pointer-based VA space unset
        wr32(&mut r620, CHANNEL_620_HANDLE_VASPACE, 0x90f1_0007); // handle-based VA space
        wr32(&mut r620, CHANNEL_620_USERD_HANDLES, 0x4e4d_00a1);
        wr32(&mut r620, CHANNEL_620_USERD_OFFSETS, 0x0000_0400);
        wr32(&mut r620, CHANNEL_620_USERD_OFFSETS + 4, 0);
        wr32(&mut r620, 0x88, 4); // engineType GR0
        wr32(&mut r620, CHANNEL_620_CID, 0xdead_0000); // caller's stale cid
        wr32(&mut r620, 0x94, 0x4e4d_00e1); // hObjectEccError
        wr32(&mut r620, 0x98, 0x0000_1234); // instanceMem.base lo
        wr32(&mut r620, 0x170, 0x0000_00aa); // tpcConfigID

        let mut v580 = [0u8; SIZE_580_CHANNEL_ALLOC];
        channel_alloc_r620_to_580(&r620, &mut v580).unwrap();

        // Unshifted prefix.
        assert_eq!(rd32(&v580, 0x00), 0x4e4d_0001);
        assert_eq!(rd32(&v580, 0x14), 0x0020_0510);
        // The handle-based VA space fills the single R580 field.
        assert_eq!(rd32(&v580, CHANNEL_VASPACE), 0x90f1_0007);
        // The USERD handle R620 wrote at +0x24 is what `gsp_route::channel`'s +0x20 read needs.
        assert_eq!(rd32(&v580, CHANNEL_580_USERD_HANDLES), 0x4e4d_00a1);
        assert_eq!(rd32(&v580, CHANNEL_580_USERD_OFFSETS), 0x0000_0400);
        assert_eq!(rd32(&v580, 0x80), 4);
        assert_eq!(rd32(&v580, CHANNEL_580_CID), 0xdead_0000);
        assert_eq!(rd32(&v580, 0x8c), 0x4e4d_00e1);
        assert_eq!(rd32(&v580, 0x90), 0x0000_1234);
        assert_eq!(rd32(&v580, 0x168), 0x0000_00aa);
        // R580 has no `tpcConfigID` follow-on and no `hHandleVASpace`: the tail padding stays 0.
        assert_eq!(rd32(&v580, 0x16c), 0);

        // A caller that named the pointer-based VA space keeps it.
        wr32(&mut r620, 0x00, 0);
        wr32(&mut r620, CHANNEL_VASPACE, 0x90f1_0009);
        channel_alloc_r620_to_580(&r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, CHANNEL_VASPACE), 0x90f1_0009);

        // Both unset stays 0 (the kernel then supplies its own device VA space).
        wr32(&mut r620, CHANNEL_VASPACE, 0);
        wr32(&mut r620, CHANNEL_620_HANDLE_VASPACE, 0);
        channel_alloc_r620_to_580(&r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, CHANNEL_VASPACE), 0);

        // A short buffer is refused instead of read out of bounds.
        assert_eq!(
            channel_alloc_r620_to_580(&r620[..CHANNEL_620_USERD_OFFSETS], &mut v580).err(),
            Some(status::INVALID_ARGUMENT.0)
        );
        assert_eq!(
            channel_alloc_r620_to_580(&r620, &mut v580[..SIZE_580_CHANNEL_ALLOC - 1]).err(),
            Some(status::INVALID_ARGUMENT.0)
        );

        // A 0x170-byte source (R620 struct read without its 4-byte `tpcConfigID` tail) still
        // carries every field that translates.
        assert_eq!(channel_alloc_r620_to_580(&r620[..0x170], &mut v580), Ok(()));
        assert_eq!(rd32(&v580, CHANNEL_580_USERD_HANDLES), 0x4e4d_00a1);
        assert_eq!(rd32(&v580, 0x80), 4);
        assert_eq!(rd32(&v580, 0x90), 0x0000_1234);

        // `cid` returned by R580 GSP-RM at +0x84 maps back to R620 +0x8c without disturbing +0x84.
        wr32(&mut v580, CHANNEL_580_CID, 0x0000_002a);
        wr32(&mut r620, CHANNEL_580_CID, 0xdead_beef);
        wr32(&mut r620, CHANNEL_620_CID, 0);
        assert_eq!(channel_alloc_580_cid_to_r620(&v580, &mut r620), Ok(()));
        assert_eq!(rd32(&r620, CHANNEL_620_CID), 0x0000_002a);
        assert_eq!(rd32(&r620, CHANNEL_580_CID), 0xdead_beef);
        assert!(is_channel_alloc_class(0xc56f));
        assert!(is_channel_alloc_class(0xca6f));
        assert!(!is_channel_alloc_class(0x2080));
        assert!(!is_channel_alloc_class(0xa06c));
    }

    #[test]
    fn target_size_matches_only_r620_resized_controls() {
        assert_eq!(target_580_size(CMD_DISP_SYSTEM_GET_ACTIVE, 20), Some(16));
        assert_eq!(target_580_size(CMD_DISP_SYSTEM_GET_ACTIVE, 16), None);
        assert_eq!(target_580_size(CMD_GPU_GET_INFO_V2, 588), Some(564));
        assert_eq!(target_580_size(CMD_GPU_GET_INFO_V2, 564), None);
        assert_eq!(target_580_size(CMD_GPU_GET_NAME_STRING, 68), Some(132));
        assert_eq!(target_580_size(CMD_GPU_GET_NAME_STRING, 132), None);
        assert_eq!(
            target_580_size(CMD_GPU_QUERY_ECC_STATUS, 1_824),
            Some(1_464)
        );
        assert_eq!(target_580_size(CMD_GPU_QUERY_ECC_STATUS, 1_464), None);
        assert_eq!(target_580_size(CMD_GPU_GET_SKYLINE_INFO, 688), Some(220));
        assert_eq!(
            target_580_size(CMD_GR_GET_GLOBAL_SM_ORDER, 10_264),
            Some(9_240)
        );
        assert_eq!(target_580_size(CMD_NVLINK_GET_STATUS, 27_704), Some(13_344));
        assert_eq!(target_580_size(CMD_THERM_COOLER_GET_INFO, 1_432), Some(528));
        assert_eq!(target_580_size(CMD_THERM_COOLER_GET_INFO, 528), None);
        assert_eq!(
            target_580_size(CMD_PMGR_PWR_MONITOR_GET_INFO, 54_352),
            Some(11_680)
        );
        assert_eq!(target_580_size(CMD_PMGR_PWR_MONITOR_GET_INFO, 11_680), None);
        assert_eq!(
            target_580_size(CMD_PMGR_PWR_POLICY_GET_INFO, 20_512),
            Some(8_620)
        );
        assert_eq!(target_580_size(CMD_PMGR_PWR_POLICY_GET_INFO, 8_620), None);
        assert_eq!(target_580_size(CMD_BINARY_API_108, 1_376), Some(992));
    }

    #[test]
    fn disp_system_get_active_roundtrip_and_clears_stale_sor() {
        let mut r620 = [0xffu8; SIZE_620_DISP_GET_ACTIVE];
        wr32(&mut r620, 0, 0);
        wr32(&mut r620, 4, 3);
        wr32(&mut r620, 8, 1);
        wr32(&mut r620, 12, 0);

        let mut v580 = [0u8; SIZE_580_DISP_GET_ACTIVE];
        encode_single_req(CMD_DISP_SYSTEM_GET_ACTIVE, &r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, 4), 3);
        assert_eq!(rd32(&v580, 8), 1);

        wr32(&mut v580, 12, 0x400);
        decode_single_reply(CMD_DISP_SYSTEM_GET_ACTIVE, &v580, &mut r620).unwrap();
        assert_eq!(rd32(&r620, 12), 0x400);
        assert_eq!(rd32(&r620, 16), 0);
    }

    #[test]
    fn gpu_name_string_translates_ascii_and_preserves_flags() {
        let mut r620 = [0xaa_u8; SIZE_620_GPU_GET_NAME];
        wr32(&mut r620, 0, 0);

        let mut v580 = [0xff_u8; SIZE_580_GPU_GET_NAME];
        encode_single_req(CMD_GPU_GET_NAME_STRING, &r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, 0), 0);

        let name = b"NVIDIA RTX A4500\0";
        v580[4..4 + name.len()].copy_from_slice(name);
        decode_single_reply(CMD_GPU_GET_NAME_STRING, &v580, &mut r620).unwrap();
        assert_eq!(rd32(&r620, 0), 0);
        assert!(r620[4..].starts_with(name));
    }

    #[test]
    fn gpu_ecc_status_expands_36_to_45_units_and_preserves_tail() {
        let mut r620 = vec![0u8; SIZE_620_GPU_ECC_STATUS];
        wr32(&mut r620, ECC_UNITS_BYTES_620 + 4, 1); // flags
        wr32(&mut r620, ECC_UNITS_BYTES_620 + 8, 0x1234_5678); // grRouteInfo

        let mut v580 = vec![0u8; SIZE_580_GPU_ECC_STATUS];
        encode_single_req(CMD_GPU_QUERY_ECC_STATUS, &r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, ECC_UNITS_BYTES_580 + 4), 1);
        assert_eq!(rd32(&v580, ECC_UNITS_BYTES_580 + 8), 0x1234_5678);

        wr32(&mut v580, 0, 0x0001_0101); // unit 0 enabled/scrub/supported
        wr32(&mut v580, 35 * 40, 0x0001_0001); // unit 35
        v580[ECC_UNITS_BYTES_580] = 1; // bFatalPoisonError
        v580[ECC_UNITS_BYTES_580 + 1] = 2; // uncorrectableError

        decode_single_reply(CMD_GPU_QUERY_ECC_STATUS, &v580, &mut r620).unwrap();
        assert_eq!(rd32(&r620, 0), 0x0001_0101);
        assert_eq!(rd32(&r620, 35 * 40), 0x0001_0001);
        assert!(r620[ECC_UNITS_BYTES_580..ECC_UNITS_BYTES_620]
            .iter()
            .all(|&b| b == 0));
        assert_eq!(r620[ECC_UNITS_BYTES_620], 1);
        assert_eq!(r620[ECC_UNITS_BYTES_620 + 1], 2);
        assert_eq!(rd32(&r620, ECC_UNITS_BYTES_620 + 4), 1);
        assert_eq!(rd32(&r620, ECC_UNITS_BYTES_620 + 8), 0x1234_5678);
    }

    #[test]
    fn skyline_info_expands_9_entries_from_24_to_76_bytes() {
        let mut r620 = vec![0xee_u8; SIZE_620_SKYLINE_INFO];
        let mut v580 = vec![0u8; SIZE_580_SKYLINE_INFO];
        encode_single_req(CMD_GPU_GET_SKYLINE_INFO, &r620, &mut v580).unwrap();

        // Populate entry 0 and entry 8 in 580 layout.
        for j in 0..12 {
            v580[j] = (j + 1) as u8;
            v580[8 * 24 + j] = (0x80 + j) as u8;
        }
        wr32(&mut v580, 12, 0x1111_2222);
        wr32(&mut v580, 16, 4);
        wr32(&mut v580, 20, 0x3333_4444);
        wr32(&mut v580, 8 * 24 + 12, 0x5555_6666);
        wr32(&mut v580, 8 * 24 + 16, 7);
        wr32(&mut v580, 8 * 24 + 20, 0x7777_8888);
        wr32(&mut v580, 216, 9);

        decode_single_reply(CMD_GPU_GET_SKYLINE_INFO, &v580, &mut r620).unwrap();
        assert_eq!(&r620[0..12], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert!(r620[12..64].iter().all(|&b| b == 0));
        assert_eq!(rd32(&r620, 64), 0x1111_2222);
        assert_eq!(rd32(&r620, 68), 4);
        assert_eq!(rd32(&r620, 72), 0x3333_4444);
        assert_eq!(rd32(&r620, 8 * 76 + 64), 0x5555_6666);
        assert_eq!(rd32(&r620, 8 * 76 + 68), 7);
        assert_eq!(rd32(&r620, 8 * 76 + 72), 0x7777_8888);
        assert_eq!(rd32(&r620, 684), 9);
    }

    #[test]
    fn global_sm_order_inserts_virtual_dpc_id_and_preserves_route_info() {
        let mut r620 = vec![0u8; SIZE_620_GLOBAL_SM_ORDER];
        // Write a recognizable 16-byte grRouteInfo at 0x2808.
        wr32(&mut r620, SM_ORDER_ROUTE_OFFSET_620, 0xdead_beef);
        wr32(&mut r620, SM_ORDER_ROUTE_OFFSET_620 + 8, 0xcafe_babe);

        let mut v580 = vec![0u8; SIZE_580_GLOBAL_SM_ORDER];
        encode_single_req(CMD_GR_GET_GLOBAL_SM_ORDER, &r620, &mut v580).unwrap();
        assert_eq!(rd32(&v580, SM_ORDER_ROUTE_OFFSET_580), 0xdead_beef);
        assert_eq!(rd32(&v580, SM_ORDER_ROUTE_OFFSET_580 + 8), 0xcafe_babe);

        // Fill SM 0 and SM 511 in 580 layout (9 u16s per entry).
        let sm0: [u16; 9] = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        for (k, w) in sm0.iter().enumerate() {
            v580[k * 2..k * 2 + 2].copy_from_slice(&w.to_le_bytes());
        }
        let sm511: [u16; 9] = [10, 11, 12, 13, 14, 15, 16, 17, 18];
        for (k, w) in sm511.iter().enumerate() {
            let off = 511 * 18 + k * 2;
            v580[off..off + 2].copy_from_slice(&w.to_le_bytes());
        }
        v580[SM_ORDER_TAIL_580..SM_ORDER_TAIL_580 + 2].copy_from_slice(&56u16.to_le_bytes());
        v580[SM_ORDER_TAIL_580 + 2..SM_ORDER_TAIL_580 + 4].copy_from_slice(&28u16.to_le_bytes());

        decode_single_reply(CMD_GR_GET_GLOBAL_SM_ORDER, &v580, &mut r620).unwrap();
        let read_u16 = |buf: &[u8], off: usize| u16::from_le_bytes([buf[off], buf[off + 1]]);
        // Expected 620 layout: [gpc, localTpc, localSm, globalTpc, virtualGpc, 0 (virtualDpcId), migTpc, ugpu, physCpc, virtTpc]
        assert_eq!(
            (0..10)
                .map(|k| read_u16(&r620, k * 2))
                .collect::<vec::Vec<_>>(),
            vec![1, 2, 3, 4, 5, 0, 6, 7, 8, 9]
        );
        assert_eq!(
            (0..10)
                .map(|k| read_u16(&r620, 511 * 20 + k * 2))
                .collect::<vec::Vec<_>>(),
            vec![10, 11, 12, 13, 14, 0, 15, 16, 17, 18]
        );
        assert_eq!(read_u16(&r620, SM_ORDER_TAIL_620), 56);
        assert_eq!(read_u16(&r620, SM_ORDER_TAIL_620 + 2), 28);
        assert_eq!(rd32(&r620, SM_ORDER_ROUTE_OFFSET_620), 0xdead_beef);
        assert_eq!(rd32(&r620, SM_ORDER_ROUTE_OFFSET_620 + 8), 0xcafe_babe);
    }

    #[test]
    fn nvlink_status_expands_64_to_128_links_and_updates_mask_len() {
        let mut r620 = vec![0u8; SIZE_620_NVLINK_STATUS];
        r620[32] = 1; // bSublinkStateInst

        let mut v580 = vec![0u8; SIZE_580_NVLINK_STATUS];
        encode_single_req(CMD_NVLINK_GET_STATUS, &r620, &mut v580).unwrap();
        assert_eq!(v580[24], 1);

        wr32(&mut v580, 0, 0x0f);
        v580[8] = 1; // lenMasks in 580
        wr32(&mut v580, 16, 0x0f);
        v580[25] = 1; // bNvleModeEnabled
        wr32(&mut v580, NVLINK_LINKS_OFFSET_580, 0x1180);
        wr32(
            &mut v580,
            NVLINK_LINKS_OFFSET_580 + NVLINK_LINK_INFO_580,
            0x2290,
        );

        decode_single_reply(CMD_NVLINK_GET_STATUS, &v580, &mut r620).unwrap();
        assert_eq!(rd32(&r620, 0), 0x0f);
        assert_eq!(r620[8], 2); // 620 MAX_MASK_SIZE
        assert_eq!(rd32(&r620, 16), 0x0f);
        assert_eq!(rd32(&r620, 24), 0);
        assert_eq!(r620[32], 1);
        assert_eq!(r620[33], 1);
        assert_eq!(r620[34], 0);
        assert_eq!(rd32(&r620, NVLINK_LINKS_OFFSET_620), 0x1180);
        assert_eq!(
            rd32(&r620, NVLINK_LINKS_OFFSET_620 + NVLINK_LINK_INFO_620),
            0x2290
        );
        assert_eq!(rd32(&r620, 27_688), 0);
        assert_eq!(r620[27_696], 0);
    }

    #[test]
    fn binapi_108_accepts_zero_unlicensed_and_rejects_nonzero() {
        let mut r620 = vec![0u8; SIZE_620_BINAPI_108];
        let mut v580 = vec![0u8; SIZE_580_BINAPI_108];
        encode_single_req(CMD_BINARY_API_108, &r620, &mut v580).unwrap();
        decode_single_reply(CMD_BINARY_API_108, &v580, &mut r620).unwrap();

        // Non-zero input or output is rejected cleanly instead of guessed.
        r620[0] = 1;
        assert_eq!(
            encode_single_req(CMD_BINARY_API_108, &r620, &mut v580),
            Err(status::NOT_SUPPORTED.0)
        );
        v580[0x84] = 1;
        assert_eq!(
            decode_single_reply(CMD_BINARY_API_108, &v580, &mut r620),
            Err(status::NOT_SUPPORTED.0)
        );
    }

    #[test]
    fn gpu_info_v2_splits_73_entries_and_answers_r620_only_indices() {
        let mut r620 = vec![0u8; SIZE_620_GPU_GET_INFO_V2];
        wr32(&mut r620, 0, 73);
        for i in 0..73u32 {
            wr32(&mut r620, 4 + i as usize * 8, i);
            wr32(&mut r620, 4 + i as usize * 8 + 4, 0xdead_0000 | i);
        }

        let plan = gpu_info_v2_plan(&r620).unwrap();
        assert_eq!(plan.total_count, 73);
        // Indices 0x00..=0x45 (70) forwarded; 0x46, 0x47, 0x48 answered locally as 0.
        assert_eq!(plan.forwarded_len, 70);

        let mut v580 = vec![0u8; SIZE_580_GPU_GET_INFO_V2];
        gpu_info_v2_encode_batch(&plan, 0, 70, &r620, &mut v580);
        assert_eq!(rd32(&v580, 0), 70);
        for j in 0..70u32 {
            assert_eq!(rd32(&v580, 4 + j as usize * 8), j);
            wr32(&mut v580, 4 + j as usize * 8 + 4, 0x1000 + j);
        }
        gpu_info_v2_decode_batch(&plan, 0, 70, &v580, &mut r620);
        gpu_info_v2_fill_r620_only(&plan, &mut r620);

        for i in 0..70u32 {
            assert_eq!(rd32(&r620, 4 + i as usize * 8 + 4), 0x1000 + i);
        }
        for i in 70..73u32 {
            assert_eq!(rd32(&r620, 4 + i as usize * 8 + 4), 0);
        }
    }

    #[test]
    fn gpu_info_v2_handles_73_duplicate_580_indices_in_two_batches() {
        let mut r620 = vec![0u8; SIZE_620_GPU_GET_INFO_V2];
        wr32(&mut r620, 0, 73);
        for i in 0..73u32 {
            wr32(&mut r620, 4 + i as usize * 8, 0x11);
        }
        let plan = gpu_info_v2_plan(&r620).unwrap();
        assert_eq!(plan.forwarded_len, 73);

        let mut v580 = vec![0u8; SIZE_580_GPU_GET_INFO_V2];
        // Batch 1: 0..70
        gpu_info_v2_encode_batch(&plan, 0, 70, &r620, &mut v580);
        assert_eq!(rd32(&v580, 0), 70);
        for j in 0..70usize {
            wr32(&mut v580, 4 + j * 8 + 4, 42);
        }
        gpu_info_v2_decode_batch(&plan, 0, 70, &v580, &mut r620);

        // Batch 2: 70..73
        gpu_info_v2_encode_batch(&plan, 70, 73, &r620, &mut v580);
        assert_eq!(rd32(&v580, 0), 3);
        for j in 0..3usize {
            wr32(&mut v580, 4 + j * 8 + 4, 99);
        }
        gpu_info_v2_decode_batch(&plan, 70, 73, &v580, &mut r620);

        assert_eq!(rd32(&r620, 4 + 69 * 8 + 4), 42);
        assert_eq!(rd32(&r620, 4 + 72 * 8 + 4), 99);

        // Invalid index (> 0x48) rejected.
        wr32(&mut r620, 4, 0x49);
        assert_eq!(
            gpu_info_v2_plan(&r620).err(),
            Some(status::INVALID_ARGUMENT.0)
        );
    }

    #[test]
    fn gr_info_handles_63_entries_and_r620_only_indices() {
        let mut nested = vec![0u8; 63 * 8];
        for i in 0..63u32 {
            wr32(&mut nested, i as usize * 8, i);
            wr32(&mut nested, i as usize * 8 + 4, 0xaaaa_0000 | i);
        }
        let route = [0x11u8; 16];
        let plan = gr_info_plan(63, &nested).unwrap();
        assert_eq!(plan.total_count, 63);
        // Indices 0x00..=0x39 (58) forwarded; 0x3a..=0x3e (5) answered locally as 0.
        assert_eq!(plan.forwarded_len, 58);

        let mut v2 = vec![0u8; SIZE_580_GR_INFO_V2];
        gr_info_encode_batch(&plan, 0, 58, &nested, &route, &mut v2);
        assert_eq!(rd32(&v2, 0), 58);
        assert_eq!(&v2[472..488], &route);
        for j in 0..58u32 {
            assert_eq!(rd32(&v2, 4 + j as usize * 8), j);
            wr32(&mut v2, 4 + j as usize * 8 + 4, 0x2000 + j);
        }
        gr_info_decode_batch(&plan, 0, 58, &v2, &mut nested);
        gr_info_fill_r620_only(&plan, &mut nested);

        for i in 0..58u32 {
            assert_eq!(rd32(&nested, i as usize * 8 + 4), 0x2000 + i);
        }
        for i in 58..63u32 {
            assert_eq!(rd32(&nested, i as usize * 8 + 4), 0);
        }

        // Invalid index (> 0x3e) rejected.
        wr32(&mut nested, 0, 0x3f);
        assert_eq!(
            gr_info_plan(63, &nested).err(),
            Some(status::INVALID_ARGUMENT.0)
        );
    }

    #[test]
    fn therm_cooler_get_info_translates_zeroed_and_rejects_nonzero() {
        let mut r620 = vec![0u8; SIZE_620_THERM_COOLER_INFO];
        let mut v580 = vec![0u8; SIZE_580_THERM_COOLER_INFO];
        encode_single_req(CMD_THERM_COOLER_GET_INFO, &r620, &mut v580).unwrap();
        r620.fill(0xff);
        decode_single_reply(CMD_THERM_COOLER_GET_INFO, &v580, &mut r620).unwrap();
        assert!(all_zero(&r620));

        v580[0] = 1;
        assert_eq!(
            decode_single_reply(CMD_THERM_COOLER_GET_INFO, &v580, &mut r620).err(),
            Some(status::INVALID_ARGUMENT.0)
        );
        v580[0] = 0;
        r620[0] = 1;
        assert_eq!(
            encode_single_req(CMD_THERM_COOLER_GET_INFO, &r620, &mut v580).err(),
            Some(status::INVALID_ARGUMENT.0)
        );
    }

    #[test]
    fn pmgr_pwr_monitor_get_info_expands_channels_rels_and_tail_masks() {
        let mut r620 = vec![0u8; SIZE_620_PWR_MONITOR_INFO];
        let mut v580 = vec![0u8; SIZE_580_PWR_MONITOR_INFO];
        encode_single_req(CMD_PMGR_PWR_MONITOR_GET_INFO, &r620, &mut v580).unwrap();

        wr32(&mut v580, 0x00, 1);
        wr32(&mut v580, 0x08, 0x000c_1c2b); // ch_mask: bit 0 active, bit 2 inactive
        wr32(&mut v580, 0x0c, 1);
        wr32(&mut v580, 0x10, 0xffff_ff00);
        wr32(&mut v580, 0x14, 0x00ff_ffff);
        wr32(&mut v580, 0x18, 100);

        // Channel 0 (active)
        let s0 = PWR_MON_CH_OFFSET;
        wr32(&mut v580, s0, 0xf501);
        wr32(&mut v580, s0 + 0x0c, 0x1000);
        wr32(&mut v580, s0 + 0x20, 0x0002_0100);
        // Channel 10 (active, with curr/pwr divisor at +0x04 and tail params at +0x24..+0x40)
        let s10 = PWR_MON_CH_OFFSET + 10 * PWR_MON_CH_STRIDE_580;
        wr32(&mut v580, s10, 0xfe04);
        wr32(&mut v580, s10 + 0x04, 0xb7_1b00);
        wr32(&mut v580, s10 + 0x24, 0x100);
        // Channel relationship mask + entry 0
        wr32(&mut v580, PWR_MON_CH_REL_MASK_580, 0x63ce);
        wr32(&mut v580, PWR_MON_CH_RELS_OFFSET_580, 0x0b05);

        decode_single_reply(CMD_PMGR_PWR_MONITOR_GET_INFO, &v580, &mut r620).unwrap();
        assert_eq!(r620[0x17], 0xff);
        assert_eq!(r620[0x18], 0xff);
        assert_eq!(r620[0x19], 0x00);
        assert_eq!(rd32(&r620, 0x18), 0x0064_00ff);
        assert_eq!(rd32(&r620, 0x1c), 0xf501);
        assert_eq!(rd32(&r620, 0x1c + 0x10), 0x1000);
        assert_eq!(rd32(&r620, 0x1c + 0x24), PWR_MON_VOLT_CORR_SLOPE_ONE);
        assert_eq!(rd32(&r620, 0x1c + 0x2c), 0x0002_0100);
        // Channel 2 is inactive: voltCorrSlope stays 0
        let d2 = PWR_MON_CH_OFFSET + 2 * PWR_MON_CH_STRIDE_620;
        assert_eq!(rd32(&r620, d2 + 0x24), 0);
        // Channel 10 shifted fields
        let d10 = PWR_MON_CH_OFFSET + 10 * PWR_MON_CH_STRIDE_620;
        assert_eq!(rd32(&r620, d10 + 0x08), 0xb7_1b00);
        assert_eq!(rd32(&r620, d10 + 0x30), 0x100);
        // chRelMask, chRels[0], and tail E255 masks
        assert_eq!(rd32(&r620, PWR_MON_CH_REL_MASK_620), 0x63ce);
        assert_eq!(rd32(&r620, PWR_MON_CH_RELS_OFFSET_620), 0x0b05);
        assert_eq!(rd32(&r620, 0xd3f0), 1);
        assert_eq!(rd32(&r620, 0xd410), 0x000c_1c2b);
        assert_eq!(rd32(&r620, 0xd430), 0x63ce);
    }

    #[test]
    fn pmgr_pwr_policy_get_info_expands_policies_rels_and_tail_masks() {
        let mut r620 = vec![0u8; SIZE_620_PWR_POLICY_INFO];
        let mut v580 = vec![0u8; SIZE_580_PWR_POLICY_INFO];
        encode_single_req(CMD_PMGR_PWR_POLICY_GET_INFO, &r620, &mut v580).unwrap();

        wr32(&mut v580, 0x00, 0x130);
        wr32(&mut v580, 0x04, 0x0007_f21f);
        wr32(&mut v580, 0x08, 0xd001);
        wr32(&mut v580, 0x10, 0x0003_0206);
        wr32(&mut v580, 0x28, 0x0002_ffff);
        v580[0x54..0x58].copy_from_slice(&[0xff, 0xff, 0x00, 0x00]);

        // Policy 2 carries the 8-byte embedded sub-struct at +0x20..+0x28.
        let s2 = PWR_POL_OFFSET_580 + 2 * PWR_POL_STRIDE_580;
        wr32(&mut v580, s2, 0x30);
        wr32(&mut v580, s2 + 0x10, 125_000);
        wr32(&mut v580, s2 + 0x20, 0x0f85_072b);
        wr32(&mut v580, s2 + 0x24, 0x1080);
        wr32(&mut v580, s2 + 0x2c, 25_001);
        wr32(&mut v580, s2 + 0xd8, 1);

        // Policy 0 has zeroed +0x20..+0x28.
        let s0 = PWR_POL_OFFSET_580;
        wr32(&mut v580, s0, 0x30);
        wr32(&mut v580, s0 + 0xd8, 1);

        wr32(&mut v580, PWR_POL_REL_MASK_580, 0xff);
        wr32(&mut v580, PWR_POL_RELS_OFFSET_580 + 4, 0x1000_0000);
        wr32(&mut v580, PWR_POL_TAIL_OFFSET_580, 2);
        wr32(&mut v580, PWR_POL_TAIL_OFFSET_580 + 0x20, 0x7fff_ffff);

        decode_single_reply(CMD_PMGR_PWR_POLICY_GET_INFO, &v580, &mut r620).unwrap();
        assert_eq!(rd32(&r620, 0x2c), 0x0003_0206);
        assert_eq!(rd32(&r620, 0x98), 0x0002_ffff);
        assert_eq!(&r620[0xc4..0xca], &[0xff, 0xff, 0x00, 0xff, 0xff, 0xff]);

        let d2 = PWR_POL_OFFSET_620 + 2 * PWR_POL_STRIDE_620;
        assert_eq!(rd32(&r620, d2 + 0x10), 125_000);
        assert_eq!(r620[d2 + 0x20], 0x02);
        assert_eq!(r620[d2 + 0x21], 0x00);
        assert_eq!(rd32(&r620, d2 + 0x38), 25_001);
        assert_eq!(rd32(&r620, d2 + 0xf8), 1);

        let d0 = PWR_POL_OFFSET_620;
        assert_eq!(rd32(&r620, d0 + 0x20), 0);
        assert_eq!(rd32(&r620, d0 + 0xf8), 1);

        assert_eq!(rd32(&r620, PWR_POL_REL_MASK_620), 0xff);
        assert_eq!(rd32(&r620, PWR_POL_RELS_OFFSET_620 + 4), 0x1000_0000);
        assert_eq!(rd32(&r620, PWR_POL_TAIL_OFFSET_620), 2);
        assert_eq!(rd32(&r620, PWR_POL_TAIL_OFFSET_620 + 0x20), 0x7fff_ffff);
        assert_eq!(rd32(&r620, 0x4fa0), 0x0007_f21f);
        assert_eq!(rd32(&r620, 0x4fc0), 0xd001);
        assert_eq!(rd32(&r620, 0x4fe0), 0x0003_0206);
        assert_eq!(rd32(&r620, 0x5000), 0xff);
    }

    #[test]
    fn therm_cooler_and_channel_and_pwr_monitor_status_translate() {
        // 0x2080_852f: empty table passes through zeroed, non-empty fails closed.
        let r620_in = vec![0u8; SIZE_620_THERM_COOLER_STATUS];
        let mut v580_buf = vec![0u8; SIZE_580_THERM_COOLER_STATUS];
        encode_single_req(CMD_THERM_COOLER_GET_STATUS, &r620_in, &mut v580_buf).unwrap();
        let mut r620_out = vec![0xffu8; SIZE_620_THERM_COOLER_STATUS];
        decode_single_reply(CMD_THERM_COOLER_GET_STATUS, &v580_buf, &mut r620_out).unwrap();
        assert!(all_zero(&r620_out));
        v580_buf[4] = 1;
        assert_eq!(
            decode_single_reply(CMD_THERM_COOLER_GET_STATUS, &v580_buf, &mut r620_out),
            Err(status::NOT_SUPPORTED.0)
        );

        // 0x2080_853a: preserves priChIdx (+0x25) and remaps ch[i] flags (+0x22 -> +0x21).
        let mut info_r620 = vec![0u8; SIZE_620_THERM_CHANNEL_INFO];
        let mut info_v580 = vec![0u8; SIZE_580_THERM_CHANNEL_INFO];
        encode_single_req(CMD_THERM_CHANNEL_GET_INFO, &info_r620, &mut info_v580).unwrap();
        wr32(&mut info_v580, 0x00, 0x1);
        wr32(&mut info_v580, 0x04, 0x1ff);
        info_v580[0x25] = 1; // priChIdx = 1
        let s1 = THERM_CH_INFO_OFFSET_580 + THERM_CH_INFO_STRIDE_580;
        info_v580[s1] = 1;
        info_v580[s1 + 0x20] = 0x01;
        info_v580[s1 + 0x22] = 0xc1; // bit 0x40 checked by libnvidia-ml
        info_v580[s1 + 0x25] = 0x06;
        decode_single_reply(CMD_THERM_CHANNEL_GET_INFO, &info_v580, &mut info_r620).unwrap();
        assert_eq!(rd32(&info_r620, 0x04), 0x1ff);
        assert_eq!(info_r620[0x25], 1);
        let d1 = THERM_CH_INFO_OFFSET_620 + THERM_CH_INFO_STRIDE_620;
        assert_eq!(info_r620[d1 + 0x20], 0x01);
        assert_eq!(info_r620[d1 + 0x21], 0xc1);
        assert_eq!(info_r620[d1 + 0x26], 0x06);

        // 0x2080_853b: preserves objMask and expands channel[1].currentTemp to +0x28 + 0x12c + 4.
        let mut st_r620 = vec![0u8; SIZE_620_THERM_CHANNEL_STATUS];
        let mut st_v580 = vec![0u8; SIZE_580_THERM_CHANNEL_STATUS];
        wr32(&mut st_r620, 0x00, 0x1);
        wr32(&mut st_r620, 0x04, 0x1ff);
        encode_single_req(CMD_THERM_CHANNEL_GET_STATUS, &st_r620, &mut st_v580).unwrap();
        assert_eq!(rd32(&st_v580, 0x04), 0x1ff);
        wr32(
            &mut st_v580,
            THERM_CH_STATUS_OFFSET + THERM_CH_STATUS_STRIDE_580 + 4,
            55u32 << 8,
        );
        decode_single_reply(CMD_THERM_CHANNEL_GET_STATUS, &st_v580, &mut st_r620).unwrap();
        assert_eq!(
            rd32(
                &st_r620,
                THERM_CH_STATUS_OFFSET + THERM_CH_STATUS_STRIDE_620 + 4
            ),
            55u32 << 8
        );

        // 0x2080_a613: forwards channelMask (+0x04) and restores totalGpuPowermW (+0x24) & tupleFull.pwrmW (+0x40 + i*0x258).
        let mut pwr_r620 = vec![0u8; SIZE_620_PWR_MONITOR_STATUS];
        let mut pwr_v580 = vec![0u8; SIZE_580_PWR_MONITOR_STATUS];
        wr32(&mut pwr_r620, 0x00, 0xff);
        wr32(&mut pwr_r620, 0x04, 0xc1c2b);
        encode_single_req(CMD_PMGR_PWR_MONITOR_GET_STATUS, &pwr_r620, &mut pwr_v580).unwrap();
        assert_eq!(rd32(&pwr_v580, 0x04), 0xc1c2b);
        wr32(&mut pwr_v580, 0x08, 31_260); // totalGpuPowermW
        wr32(&mut pwr_v580, 0x0c + 0x18, 31_260); // ch[0].tupleFull.pwrmW
        wr32(
            &mut pwr_v580,
            0x0c + PWR_MON_STATUS_CH_STRIDE_580 + 0x18,
            15_632,
        );
        decode_single_reply(CMD_PMGR_PWR_MONITOR_GET_STATUS, &pwr_v580, &mut pwr_r620).unwrap();
        assert_eq!(rd32(&pwr_r620, 0x04), 0xc1c2b);
        assert_eq!(rd32(&pwr_r620, 0x24), 31_260);
        assert_eq!(rd32(&pwr_r620, 0x40), 31_260);
        assert_eq!(rd32(&pwr_r620, 0x40 + PWR_MON_STATUS_CH_STRIDE_620), 15_632);

        // 0x0073_1369 (DP_GET_CAPS): forwards subDeviceInstance/sorIndex and shifts DSC (+32 -> +36).
        let mut dp_r620 = [0u8; SIZE_620_DISP_DP_GET_CAPS];
        let mut dp_v580 = [0u8; SIZE_580_DISP_DP_GET_CAPS];
        wr32(&mut dp_r620, 0x00, 0);
        wr32(&mut dp_r620, 0x04, 2);
        encode_single_req(CMD_DISP_DP_GET_CAPS, &dp_r620, &mut dp_v580).unwrap();
        assert_eq!(rd32(&dp_v580, 0x04), 2);
        wr32(&mut dp_v580, 0x08, 1); // maxLinkRate
        dp_v580[31] = 1; // bPollingEnabledForDpMstDetection
        dp_v580[32] = 1; // DSC.bDscSupported
        wr32(&mut dp_v580, 56, 12); // DSC.lineBufferBitDepth (last u32)
        decode_single_reply(CMD_DISP_DP_GET_CAPS, &dp_v580, &mut dp_r620).unwrap();
        assert_eq!(rd32(&dp_r620, 0x08), 1);
        assert_eq!(dp_r620[31], 1);
        assert_eq!(dp_r620[32], 0);
        assert_eq!(dp_r620[33], 0);
        assert_eq!(dp_r620[36], 1);
        assert_eq!(rd32(&dp_r620, 60), 12);

        // 0x0073_0282 (HDCP_CTRL): 2,600 B <-> 2,608 B with common 2,599-byte prefix.
        let mut hdcp_r620 = vec![0u8; SIZE_620_HDCP_CTRL];
        let mut hdcp_v580 = vec![0u8; SIZE_580_HDCP_CTRL];
        wr32(&mut hdcp_r620, 0x04, 0x0100_0000);
        wr32(&mut hdcp_r620, 0x0c, 0x0000_000c);
        encode_single_req(CMD_DISP_SPECIFIC_HDCP_CTRL, &hdcp_r620, &mut hdcp_v580).unwrap();
        assert_eq!(rd32(&hdcp_v580, 0x04), 0x0100_0000);
        assert_eq!(rd32(&hdcp_v580, 0x0c), 0x0000_000c);
        hdcp_v580[0x0a26] = 1; // bPendingKsvListReady
        decode_single_reply(CMD_DISP_SPECIFIC_HDCP_CTRL, &hdcp_v580, &mut hdcp_r620).unwrap();
        assert_eq!(hdcp_r620[0x0a26], 1);
        assert_eq!(hdcp_r620[0x0a2f], 0);

        // 0x2080_a61a (PWR_POLICY_GET_CONTROL): 4,432 B <-> 13,876 B.
        let mut ctl_r620 = vec![0u8; SIZE_620_PWR_POLICY_CONTROL];
        let mut ctl_v580 = vec![0u8; SIZE_580_PWR_POLICY_CONTROL];
        wr32(&mut ctl_r620, 0x10, 0x4);
        encode_single_req(CMD_PMGR_PWR_POLICY_GET_CONTROL, &ctl_r620, &mut ctl_v580).unwrap();
        assert_eq!(rd32(&ctl_v580, 0x10), 0x4);
        wr32(&mut ctl_v580, 0x0c, 0xff);
        wr32(&mut ctl_v580, 0x14 + 2 * 0x7c, 0x0100_0003); // policies[2] type=3, bEnabled=1
        wr32(&mut ctl_v580, 0x14 + 2 * 0x7c + 4, 90_000); // limitCurr = 90000 mW
        wr32(&mut ctl_v580, 0x0f94, 0x1);
        wr32(&mut ctl_v580, 0x0f98, 0xdead_beef);
        decode_single_reply(CMD_PMGR_PWR_POLICY_GET_CONTROL, &ctl_v580, &mut ctl_r620).unwrap();
        assert_eq!(rd32(&ctl_r620, 0x0c), 0xff);
        assert_eq!(rd32(&ctl_r620, 0x10), 0x4);
        assert_eq!(rd32(&ctl_r620, 0x35d0), 0x4);
        assert_eq!(rd32(&ctl_r620, 0x14 + 2 * 0xc4), 0x0100_0003);
        assert_eq!(rd32(&ctl_r620, 0x14 + 2 * 0xc4 + 4), 90_000);
        assert_eq!(rd32(&ctl_r620, 0x3114), 0x1);
        assert_eq!(rd32(&ctl_r620, 0x35f0), 0x1);
        assert_eq!(rd32(&ctl_r620, 0x3118), 0xdead_beef);

        // 0x0073_1158 (DFP_INIT_MUX_DATA): 16 B <-> 12 B.
        let mut mux_r620 = [0u8; SIZE_620_DFP_INIT_MUX_DATA];
        let mut mux_v580 = [0u8; SIZE_580_DFP_INIT_MUX_DATA];
        mux_r620[..SIZE_580_DFP_INIT_MUX_DATA]
            .copy_from_slice(&[1, 2, 3, 4, 0x10, 0x20, 0x30, 0x40, 0xaa, 0xbb, 0xcc, 0xdd]);
        mux_r620[12..16].copy_from_slice(&[0xee, 0xff, 0, 0]);
        encode_single_req(CMD_DISP_DFP_INIT_MUX_DATA, &mux_r620, &mut mux_v580).unwrap();
        assert_eq!(
            &mux_v580,
            &[1, 2, 3, 4, 0x10, 0x20, 0x30, 0x40, 0xaa, 0xbb, 0xcc, 0xdd]
        );
        mux_r620.fill(0x55);
        decode_single_reply(CMD_DISP_DFP_INIT_MUX_DATA, &mux_v580, &mut mux_r620).unwrap();
        assert_eq!(
            &mux_r620[..12],
            &[1, 2, 3, 4, 0x10, 0x20, 0x30, 0x40, 0xaa, 0xbb, 0xcc, 0xdd]
        );
        assert_eq!(&mux_r620[12..16], &[0, 0, 0, 0]);

        // 0xc372_0101 (IS_MODE_POSSIBLE): 92-byte NVC372_CTRL_IMP_HEAD shift (+0x46 -> +0x44).
        let mut imp_r620 = vec![0u8; SIZE_IMP];
        let mut imp_v580 = vec![0u8; SIZE_IMP];
        imp_r620[4] = 1; // numHeads
        imp_r620[5] = 2; // numWindows
        for idx in [0usize, 7usize] {
            let h = IMP_HEADS_OFFSET + idx * IMP_HEAD_STRIDE;
            imp_r620[h] = idx as u8;
            wr32(&mut imp_r620, h + 0x04, 594_000); // maxPixelClkKHz (4K60)
            imp_r620[h + 0x43] = 1; // bLtmAllowed
            imp_r620[h + 0x44] = 1; // R620 bBiCubicScalingAllowed
            imp_r620[h + 0x45] = 0x77; // R620 pad
                                       // R620 minFrameIdle (leading=90, trailing=8 -> u16 LE), lut=2, cursor=8, tileMask=1, bEnableDsc=1, dscBpp=0x0080
            imp_r620[h + 0x46..h + 0x4a].copy_from_slice(&[90, 0, 8, 0]);
            imp_r620[h + 0x4a] = 2; // lut (NVC372_CTRL_IMP_LUT_USAGE_1025)
            imp_r620[h + 0x4b] = 8; // cursorSize32p
            imp_r620[h + 0x4c] = 1; // tileMask
            imp_r620[h + 0x4d] = 1; // bEnableDsc
            imp_r620[h + 0x4e..h + 0x50].copy_from_slice(&[0x80, 0x00]); // dscTargetBppX16
            wr32(&mut imp_r620, h + 0x50, 0x5); // possibleDscSliceCountMask
            imp_r620[h + 0x5b] = 1; // bDisableMidFrameAndDWCFWatermark
        }
        imp_r620[IMP_WINDOWS_OFFSET + 8] = 0x42;
        wr32(&mut imp_r620, 1896, 0x2); // options = NEED_MIN_VPSTATE
        encode_single_req(CMD_DISP_IS_MODE_POSSIBLE, &imp_r620, &mut imp_v580).unwrap();
        for idx in [0usize, 7usize] {
            let h = IMP_HEADS_OFFSET + idx * IMP_HEAD_STRIDE;
            assert_eq!(rd32(&imp_v580, h + 0x04), 594_000);
            assert_eq!(imp_v580[h + 0x43], 1);
            assert_eq!(&imp_v580[h + 0x44..h + 0x48], &[90, 0, 8, 0]);
            assert_eq!(imp_v580[h + 0x48], 2); // R580 lut
            assert_eq!(imp_v580[h + 0x49], 8); // R580 cursorSize32p
            assert_eq!(imp_v580[h + 0x4a], 1); // R580 tileMask
            assert_eq!(imp_v580[h + 0x4b], 1); // R580 bEnableDsc
            assert_eq!(&imp_v580[h + 0x4c..h + 0x4e], &[0x80, 0x00]); // dscTargetBppX16
            assert_eq!(&imp_v580[h + 0x4e..h + 0x50], &[0, 0]); // R580 alignment pad
            assert_eq!(rd32(&imp_v580, h + 0x50), 0x5);
            assert_eq!(imp_v580[h + 0x5b], 1);
        }
        assert_eq!(imp_v580[IMP_WINDOWS_OFFSET + 8], 0x42);
        assert_eq!(rd32(&imp_v580, 1896), 0x2);

        imp_v580[1904] = 1; // bIsPossible = TRUE
        wr32(&mut imp_v580, 1924, 1_500_000); // minRequiredBandwidthKBPS
        wr32(&mut imp_v580, 1972, 675_000); // dispClkKHz
        imp_v580[2036..2044].copy_from_slice(b"HUBCLK\0\0"); // worstCaseDomain
        decode_single_reply(CMD_DISP_IS_MODE_POSSIBLE, &imp_v580, &mut imp_r620).unwrap();
        // Reply decode preserves R620 head inputs and copies output block.
        assert_eq!(imp_r620[IMP_HEADS_OFFSET + 0x44], 1);
        assert_eq!(imp_r620[IMP_HEADS_OFFSET + 0x4a], 2);
        assert_eq!(imp_r620[1904], 1);
        assert_eq!(rd32(&imp_r620, 1924), 1_500_000);
        assert_eq!(rd32(&imp_r620, 1972), 675_000);
        assert_eq!(&imp_r620[2036..2044], b"HUBCLK\0\0");

        // 0x2080_a630 (PWR_POLICY_LIMIT_INFO): 1,160 B <-> 2,340 B.
        let mut a630_r620 = vec![0u8; SIZE_620_PWR_POLICY_LIMIT_INFO_A630];
        let mut a630_v580 = vec![0u8; SIZE_580_PWR_POLICY_LIMIT_INFO_A630];
        encode_single_req(
            CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630,
            &a630_r620,
            &mut a630_v580,
        )
        .unwrap();
        wr32(&mut a630_v580, 0, 0xff);
        wr32(&mut a630_v580, 4, 0x0000_0001);
        a630_v580[0x08] = 0x60;
        a630_v580[0x09] = 0x60;
        a630_v580[0x0a] = 0x03;
        wr32(&mut a630_v580, 0x08 + 4, 1_000);
        decode_single_reply(
            CMD_PMGR_PWR_POLICY_LIMIT_INFO_A630,
            &a630_v580,
            &mut a630_r620,
        )
        .unwrap();
        assert_eq!(rd32(&a630_r620, 4), 1);
        assert_eq!(a630_r620[0x24], 0x60);
        assert_eq!(a630_r620[0x26], 0x03);
        assert_eq!(rd32(&a630_r620, 0x28), 1_000);

        // 0x2080_a631 (PWR_POLICY_LIMIT_GET): 392 B <-> 804 B.
        let mut a631_r620 = vec![0u8; SIZE_620_PWR_POLICY_LIMIT_GET_A631];
        let mut a631_v580 = vec![0u8; SIZE_580_PWR_POLICY_LIMIT_392];
        wr32(&mut a631_r620, 4, 0x1);
        encode_single_req(
            CMD_PMGR_PWR_POLICY_LIMIT_GET_A631,
            &a631_r620,
            &mut a631_v580,
        )
        .unwrap();
        assert_eq!(rd32(&a631_v580, 4), 0x1);
        wr32(&mut a631_v580, 0x08, 0x6060);
        wr32(&mut a631_v580, 0x0c, 125_000);
        decode_single_reply(
            CMD_PMGR_PWR_POLICY_LIMIT_GET_A631,
            &a631_v580,
            &mut a631_r620,
        )
        .unwrap();
        assert_eq!(rd32(&a631_r620, 0x24), 0x6060);
        assert_eq!(rd32(&a631_r620, 0x28), 125_000);

        // 0x2080_e633 / 0x2080_e634 (PWR_POLICY_LIMIT_SET): 392 B <-> 808 B.
        for cmd in [
            CMD_PMGR_PWR_POLICY_LIMIT_SET_E633,
            CMD_PMGR_PWR_POLICY_LIMIT_SET_E634,
        ] {
            let mut set_r620 = vec![0u8; SIZE_620_PWR_POLICY_LIMIT_SET_E63X];
            let mut set_v580 = vec![0u8; SIZE_580_PWR_POLICY_LIMIT_392];
            wr32(&mut set_r620, 4, 0x1);
            wr32(&mut set_r620, 0x28 + 4, 125_000);
            set_r620[0x28 + 8] = 0xf7;
            encode_single_req(cmd, &set_r620, &mut set_v580).unwrap();
            assert_eq!(rd32(&set_v580, 4), 0x1);
            assert_eq!(rd32(&set_v580, 0x08 + 4), 125_000);
            assert_eq!(set_v580[0x08 + 8], 0xf7);
            let mut rt_r620 = vec![0u8; SIZE_620_PWR_POLICY_LIMIT_SET_E63X];
            decode_single_reply(cmd, &set_v580, &mut rt_r620).unwrap();
            assert_eq!(rd32(&rt_r620, 0x2c), 125_000);
            assert_eq!(rt_r620[0x30], 0xf7);
        }
    }
}
