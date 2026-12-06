//! NVPCF Dynamic Boost 2.0 (`NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO`, `0x0000_013b`).
//!
//! Matches OpenRM `cliresCtrlCmdSystemNVPCFGetPowerModeInfo_IMPL`
//! (`src/nvidia/src/kernel/rmapi/client_resource.c`) and `platform/nvpcf.h` without
//! emitting `memcpy`/`memset`/`memmove` or exceeding the kernel 1,024-byte stack frame gate.

use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub const CMD_NVPCF_GET_POWER_MODE_INFO: u32 = 0x0000_013b;
pub const SIZE_580_NVPCF: usize = 876;
pub const SIZE_620_NVPCF: usize = 896;

pub const ACPI_DSM_FUNCTION_NVPCF_2X: u32 = 9;
pub const ACPI_DSM_FUNCTION_NVPCF: u32 = 11;
pub const ACPI_DSM_FUNCTION_NVPCF_3X: u32 = 12;

pub const NVPCF_REV_1X: u32 = 0x100;
pub const NVPCF_REV_2X: u32 = 0x200;
pub const NVPCF_REV_3X: u32 = 0x300;

const DSM_1X_FUNC_GET_SUPPORTED: u32 = 0;
const DSM_1X_FUNC_GET_STATIC_CONFIG_TABLES: u32 = 1;
const DSM_1X_FUNC_GET_DYNAMIC_PARAMS: u32 = 2;

const DSM_2X_FUNC_GET_SUPPORTED: u32 = 0;
const DSM_2X_FUNC_GET_STATIC_CONFIG_TABLES: u32 = 1;
const DSM_2X_FUNC_GET_DYNAMIC_PARAMS: u32 = 2;
const DSM_2X_FUNC_GET_DC_SYSTEM_POWER_LIMITS_TABLE: u32 = 8;
const DSM_2X_FUNC_CPU_TDP_LIMIT_CONTROL: u32 = 9;

const CASE_1X_GET_SUPPORTED: u32 = 0;
const CASE_1X_GET_DYNAMIC: u32 = 1;
const CASE_2X_GET_SUPPORTED: u32 = 2;
const CASE_2X_GET_DYNAMIC: u32 = 3;
const CASE_2X_GET_STATIC: u32 = 4;
const CASE_2X_GET_DC_SYSTEM_POWER_LIMITS: u32 = 5;
const CASE_2X_CPU_TDP_LIMIT_CONTROL: u32 = 6;
const CASE_1X_GET_STATIC: u32 = 7;

const DEFAULT_BASE_SAMPLING_PERIOD_MS: u16 = 100;
const DEFAULT_SAMPLING_MULTIPLIER: u16 = 1;
const DEFAULT_EWMA_WEIGHT: u8 = 232;
const DEFAULT_INCREASE_GAIN_UFXP4_12: u16 = 3686;
const DEFAULT_DECREASE_GAIN_UFXP4_12: u16 = 4096;
const FILTER_TYPE_EWMA: u8 = 0;
const FILTER_TYPE_MOVING_MAX: u8 = 1;
const QBOOST_LARGE_POSITIVE_MW: i32 = 10_000_000;
const SYSPWRLIMIT_TYPE_BASE: u32 = 1;

const OFF_SUPPORTED_FUNCS: usize = 0x000;
const OFF_TPP: usize = 0x008;
const OFF_RATED_TGP: usize = 0x00c;
const OFF_NVPCF_FUNC: usize = 0x010;
const OFF_SUB_FUNC: usize = 0x014;
const OFF_CTGP_OFFSET_MW: usize = 0x018;
const OFF_TARGET_TPP_OFFSET_MW: usize = 0x01c;
const OFF_MAX_OUTPUT_OFFSET_MW: usize = 0x020;
const OFF_MIN_OUTPUT_OFFSET_MW: usize = 0x024;
const OFF_CTGP_BATT_OFFSET_MW: usize = 0x028;
const OFF_TARGET_TPP_BATT_OFFSET_MW: usize = 0x02c;
const OFF_MAX_OUTPUT_BATT_OFFSET_MW: usize = 0x030;
const OFF_MIN_OUTPUT_BATT_OFFSET_MW: usize = 0x034;
const OFF_DC_ROS_RESERVE_MW: usize = 0x038;
const OFF_DC_TSP_LONG_MA: usize = 0x03c;
const OFF_DC_TSP_SHORT_MA: usize = 0x040;
const OFF_ENABLE_FOR_AC: usize = 0x044;
const OFF_ENABLE_FOR_DC: usize = 0x045;
const OFF_VERSION: usize = 0x046;
const OFF_SAMPLING_PERIOD_MS: usize = 0x048;
const OFF_SAMPLING_MULTI: usize = 0x04a;
const OFF_FILTER_TYPE: usize = 0x04c;
const OFF_FILTER_PARAM: usize = 0x04d;
const OFF_FILTER_RESERVED: usize = 0x04e;
const OFF_IS_BOOST_CONTROLLER: usize = 0x050;
const OFF_INC_RATIO: usize = 0x052;
const OFF_DEC_RATIO: usize = 0x054;
const OFF_SUPPORT_BATT: usize = 0x056;
const OFF_CPU_TYPE: usize = 0x057;
const OFF_GPU_TYPE: usize = 0x058;
const OFF_SYS_PWR_INDEX: usize = 0x05c;
const OFF_SYS_PWR_GET_INFO: usize = 0x060;
const SYS_PWR_ENTRY_STRIDE: usize = 24;
const SYS_PWR_MAX_ENTRIES: usize = 32;
const OFF_IS_TSP_SUPPORTED: usize = 0x360;
const OFF_SYS_PWR_LIMITS_VERSION: usize = 0x361;
const OFF_TYPE: usize = 0x364;
const OFF_CPU_TDP_MW: usize = 0x368;
const OFF_CPU_TDP_CONTROL_TYPE: usize = 0x36c;

/// OS backend for `\_SB.NPCF._DSM` calls.
pub trait NvpcfAcpi {
    /// Returns two 256-byte scratch buffers `(in_buf, out_buf)` for staging ACPI `_DSM` payloads
    /// without placing large arrays on the kernel stack.
    fn work_bufs(&mut self) -> (&mut [u8; 256], &mut [u8; 256]);

    /// Evaluates NVPCF `_DSM(rev, subfunc, &in_buf[..in_len])` into `&mut out_buf[..out_max]`,
    /// returning the output byte count or an `NV_STATUS` error code.
    fn dsm(&mut self, rev: u32, subfunc: u32, in_len: usize, out_max: usize) -> Result<usize, u32>;
}

#[inline]
fn rd16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn rd32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn wr16(buf: &mut [u8], off: usize, v: u16) {
    let b = v.to_le_bytes();
    buf[off] = core::hint::black_box(b[0]);
    buf[off + 1] = core::hint::black_box(b[1]);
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
fn zero_buf(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = core::hint::black_box(0u8);
    }
}

fn validate_static_checksum(buf: &[u8]) -> bool {
    if !(2..=255).contains(&buf.len()) {
        return false;
    }
    let mut sum = 0u8;
    for &b in &buf[..buf.len() - 1] {
        sum = sum.wrapping_add(b);
    }
    let checksum = (!sum).wrapping_add(1);
    checksum == buf[buf.len() - 1]
}

#[inline(never)]
fn handle_supported(
    acpi: &mut impl NvpcfAcpi,
    rev: u32,
    subfunc: u32,
    params: &mut [u8],
) -> NvStatus {
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..4]);
        zero_buf(&mut out_buf[..4]);
    }
    let Ok(n) = acpi.dsm(rev, subfunc, 4, 4) else {
        return status::NOT_SUPPORTED;
    };
    if n != 4 {
        return status::NOT_SUPPORTED;
    }
    let supported = rd32(acpi.work_bufs().1, 0);
    wr32(params, OFF_SUPPORTED_FUNCS, supported);
    if (supported & 1) == 0 {
        return status::NOT_SUPPORTED;
    }
    status::OK
}

#[inline(never)]
fn handle_dynamic_1x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..12]);
        zero_buf(&mut out_buf[..12]);
        in_buf[0] = 0x10;
        in_buf[1] = 4;
        in_buf[2] = 2;
        in_buf[4] = 4;
    }
    let Ok(n) = acpi.dsm(NVPCF_REV_1X, DSM_1X_FUNC_GET_DYNAMIC_PARAMS, 12, 12) else {
        return status::NOT_SUPPORTED;
    };
    if n < 12 {
        return status::NOT_SUPPORTED;
    }
    let word = rd32(acpi.work_bufs().1, 8);
    wr32(params, OFF_TPP, word & 0xffff);
    wr32(params, OFF_RATED_TGP, word >> 16);
    status::OK
}

#[inline(never)]
fn handle_dynamic_2x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    let version = params[OFF_VERSION];
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..245]);
        zero_buf(&mut out_buf[..245]);
        in_buf[0] = version;
        in_buf[1] = 5;
        in_buf[2] = 16;
        in_buf[3] = 28;
        in_buf[4] = 0;
    }
    let Ok(n) = acpi.dsm(NVPCF_REV_2X, DSM_2X_FUNC_GET_DYNAMIC_PARAMS, 245, 245) else {
        return status::NOT_SUPPORTED;
    };
    let out_buf = acpi.work_bufs().1;
    if !(21..=245).contains(&n) {
        return status::INVALID_DATA;
    }
    if out_buf[0] != version || out_buf[1] != 5 || out_buf[2] != 16 || out_buf[3] != 28 {
        return status::INVALID_DATA;
    }
    let entry_count = out_buf[4] as usize;
    if n < 21 + entry_count * 28 {
        return status::INVALID_DATA;
    }

    let common_param0 = rd32(out_buf, 5);
    let require_dc_sys_table = version >= 0x22;
    let allow_dc_ros_override = version >= 0x23;
    let support_dc_tsp = version >= 0x24;

    for idx in 0..entry_count {
        let off = 21 + idx * 28;
        let ep0 = rd32(out_buf, off);
        let ep1 = rd32(out_buf, off + 4);
        let ep2 = rd32(out_buf, off + 8);
        let ep3 = rd32(out_buf, off + 12);
        let ep4 = rd32(out_buf, off + 16);
        let ep5 = rd32(out_buf, off + 20);
        let ep6 = rd32(out_buf, off + 24);

        params[OFF_ENABLE_FOR_AC] = u8::from(((ep0 >> 8) & 1) == 0);
        wr32(
            params,
            OFF_CTGP_OFFSET_MW,
            (125i32.wrapping_mul((common_param0 as u16) as i16 as i32)) as u32,
        );
        wr32(
            params,
            OFF_TARGET_TPP_OFFSET_MW,
            (125i32.wrapping_mul((ep1 as u16) as i16 as i32)) as u32,
        );
        wr32(
            params,
            OFF_MAX_OUTPUT_OFFSET_MW,
            (125i32.wrapping_mul((ep2 as u16) as i16 as i32)) as u32,
        );
        wr32(
            params,
            OFF_MIN_OUTPUT_OFFSET_MW,
            (125i32.wrapping_mul((ep3 as u16) as i16 as i32)) as u32,
        );
        params[OFF_ENABLE_FOR_DC] = u8::from(((ep0 >> 9) & 1) == 0);
        wr32(
            params,
            OFF_MAX_OUTPUT_BATT_OFFSET_MW,
            QBOOST_LARGE_POSITIVE_MW as u32,
        );
        wr32(params, OFF_MIN_OUTPUT_BATT_OFFSET_MW, 0);

        if !require_dc_sys_table {
            wr32(
                params,
                OFF_CTGP_BATT_OFFSET_MW,
                (125i32.wrapping_mul(((common_param0 >> 16) as u16) as i16 as i32)) as u32,
            );
            wr32(
                params,
                OFF_TARGET_TPP_BATT_OFFSET_MW,
                (125i32.wrapping_mul(((ep1 >> 16) as u16) as i16 as i32)) as u32,
            );
        }
        if allow_dc_ros_override {
            wr32(params, OFF_DC_ROS_RESERVE_MW, ep4);
        }
        if support_dc_tsp {
            wr32(params, OFF_DC_TSP_LONG_MA, ep5);
            wr32(params, OFF_DC_TSP_SHORT_MA, ep6);
        }
    }
    status::OK
}

fn parse_static_v20(data: &[u8], params: &mut [u8]) -> NvStatus {
    if data.len() < 5 {
        return status::NOT_SUPPORTED;
    }
    let version = data[0];
    let header_size = data[1] as usize;
    let common_size = data[2] as usize;
    let entry_size = data[3] as usize;
    let entry_count = data[4] as usize;
    if !matches!(version, 0x20 | 0x21) {
        return status::NOT_SUPPORTED;
    }
    if header_size != 5 || common_size != 2 || entry_size != 0x0f || entry_count == 0 {
        return status::INVALID_DATA;
    }
    if header_size + common_size + entry_count * entry_size != data.len() {
        return status::INVALID_DATA;
    }
    let sampling_period_ms = rd16(data, header_size);
    if sampling_period_ms == 0 {
        return status::INVALID_DATA;
    }
    wr16(params, OFF_SAMPLING_PERIOD_MS, sampling_period_ms);

    for i in 0..entry_count {
        let off = header_size + common_size + i * entry_size;
        let flags0 = data[off];
        let sampling_multi = rd16(data, off + 1);
        let filter_params = rd32(data, off + 3);
        let param0 = rd32(data, off + 7);
        let param1 = rd32(data, off + 11);
        match flags0 & 0xf {
            1 => {
                wr16(params, OFF_SAMPLING_MULTI, sampling_multi);
                let ftype = (filter_params & 0xff) as u8;
                params[OFF_FILTER_TYPE] = ftype;
                wr16(
                    params,
                    OFF_FILTER_RESERVED,
                    ((filter_params >> 16) & 0xffff) as u16,
                );
                params[OFF_FILTER_PARAM] = ((filter_params >> 8) & 0xff) as u8;
                params[OFF_IS_BOOST_CONTROLLER] = 1;
                wr16(params, OFF_INC_RATIO, (param0 & 0xffff) as u16);
                wr16(params, OFF_DEC_RATIO, ((param0 >> 16) & 0xffff) as u16);
                params[OFF_SUPPORT_BATT] = (param1 & 1) as u8;
            }
            2 => {
                wr16(params, OFF_SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
                params[OFF_FILTER_TYPE] = FILTER_TYPE_EWMA;
                params[OFF_FILTER_PARAM] = 0;
                params[OFF_IS_BOOST_CONTROLLER] = 0;
                wr16(params, OFF_INC_RATIO, 0);
                wr16(params, OFF_DEC_RATIO, 0);
                params[OFF_SUPPORT_BATT] = 0;
            }
            _ => {}
        }
    }
    params[OFF_VERSION] = version;
    status::OK
}

fn parse_static_v22(data: &[u8], params: &mut [u8]) -> NvStatus {
    if data.len() < 4 {
        return status::NOT_SUPPORTED;
    }
    let version = data[0];
    let header_size = data[1] as usize;
    let entry_size = data[2] as usize;
    let entry_count = data[3] as usize;
    if !matches!(version, 0x22..=0x25) {
        return status::NOT_SUPPORTED;
    }
    if header_size != 4 || entry_size != 5 || entry_count == 0 {
        return status::INVALID_DATA;
    }
    if header_size + entry_count * entry_size != data.len() {
        return status::INVALID_DATA;
    }

    let mut last_param0 = 0u32;
    for i in 0..entry_count {
        let off = header_size + i * entry_size;
        let flags0 = data[off];
        let param0 = rd32(data, off + 1);
        last_param0 = param0;
        match flags0 & 0xf {
            1 => {
                wr16(params, OFF_SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
                params[OFF_FILTER_TYPE] = FILTER_TYPE_EWMA;
                params[OFF_FILTER_PARAM] = DEFAULT_EWMA_WEIGHT;
                params[OFF_IS_BOOST_CONTROLLER] = 1;
                wr16(params, OFF_INC_RATIO, DEFAULT_INCREASE_GAIN_UFXP4_12);
                wr16(params, OFF_DEC_RATIO, DEFAULT_DECREASE_GAIN_UFXP4_12);
                params[OFF_SUPPORT_BATT] = (param0 & 1) as u8;
            }
            2 => {
                wr16(params, OFF_SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
                params[OFF_FILTER_TYPE] = FILTER_TYPE_EWMA;
                params[OFF_FILTER_PARAM] = 0;
                params[OFF_IS_BOOST_CONTROLLER] = 0;
                wr16(params, OFF_INC_RATIO, 0);
                wr16(params, OFF_DEC_RATIO, 0);
                params[OFF_SUPPORT_BATT] = 0;
            }
            _ => {}
        }
    }

    if version == 0x25 && params.len() >= OFF_CPU_TDP_CONTROL_TYPE + 4 {
        let ctrl_type = u32::from(((last_param0 >> 1) & 0xf) == 1);
        wr32(params, OFF_CPU_TDP_CONTROL_TYPE, ctrl_type);
    }

    params[OFF_VERSION] = version;
    wr16(
        params,
        OFF_SAMPLING_PERIOD_MS,
        DEFAULT_BASE_SAMPLING_PERIOD_MS,
    );
    status::OK
}

#[inline(never)]
fn handle_static_2x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..255]);
        zero_buf(&mut out_buf[..255]);
    }
    let Ok(n) = acpi.dsm(NVPCF_REV_2X, DSM_2X_FUNC_GET_STATIC_CONFIG_TABLES, 255, 255) else {
        return status::NOT_SUPPORTED;
    };
    let buf = acpi.work_bufs().1;
    if !(2..=255).contains(&n) || !validate_static_checksum(&buf[..n]) {
        return status::NOT_SUPPORTED;
    }
    let data = &buf[..n - 1];
    if data.len() < 3 {
        return status::NOT_SUPPORTED;
    }
    let sys_ver = data[0];
    let sys_hdr = data[1] as usize;
    let sys_common = data[2] as usize;
    if sys_ver != 0x20 || sys_hdr != 3 || sys_common != 1 {
        return status::NOT_SUPPORTED;
    }
    let ctrl_off = sys_hdr + sys_common;
    if data.len() < ctrl_off {
        return status::NOT_SUPPORTED;
    }
    let common0 = data[sys_hdr];
    params[OFF_CPU_TYPE] = common0 & 0xf;
    params[OFF_GPU_TYPE] = (common0 >> 4) & 0xf;

    let ctrl = &data[ctrl_off..];
    let st = match parse_static_v22(ctrl, params) {
        s if s == status::NOT_SUPPORTED => parse_static_v20(ctrl, params),
        s => s,
    };
    if st != status::OK {
        status::NOT_SUPPORTED
    } else {
        status::OK
    }
}

#[inline(never)]
fn handle_static_1x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..255]);
        zero_buf(&mut out_buf[..255]);
    }
    let Ok(n) = acpi.dsm(NVPCF_REV_1X, DSM_1X_FUNC_GET_STATIC_CONFIG_TABLES, 255, 255) else {
        return status::NOT_SUPPORTED;
    };
    let buf = acpi.work_bufs().1;
    if !(2..=255).contains(&n) || !validate_static_checksum(&buf[..n]) {
        return status::NOT_SUPPORTED;
    }
    let data = &buf[..n - 1];
    if data.len() < 4 {
        return status::NOT_SUPPORTED;
    }
    let sys_ver = data[0];
    let sys_hdr = data[1] as usize;
    let sys_entry = data[2] as usize;
    let sys_cnt = data[3] as usize;
    if sys_ver != 0x10 || sys_hdr != 4 || sys_entry != 9 || sys_cnt == 0 {
        return status::NOT_SUPPORTED;
    }
    let topo_off = sys_hdr + sys_entry * sys_cnt;
    if data.len() < topo_off + 4 {
        return status::NOT_SUPPORTED;
    }
    for i in 0..sys_cnt {
        let off = sys_hdr + i * sys_entry;
        match data[off] & 0xf {
            1 => params[OFF_CPU_TYPE] = 0, // Intel
            2 => params[OFF_GPU_TYPE] = 0, // NVIDIA
            3 => params[OFF_CPU_TYPE] = 1, // AMD
            _ => {}
        }
    }
    let topo_ver = data[topo_off];
    let topo_hdr = data[topo_off + 1] as usize;
    let topo_entry = data[topo_off + 2] as usize;
    let topo_cnt = data[topo_off + 3] as usize;
    if topo_ver != 0x10 || topo_hdr != 4 || topo_entry != 5 {
        return status::NOT_SUPPORTED;
    }
    let ctrl_off = topo_off + topo_hdr + topo_entry * topo_cnt;
    if data.len() < ctrl_off + 6 {
        return status::NOT_SUPPORTED;
    }
    let ctrl = &data[ctrl_off..];
    let c_ver = ctrl[0];
    let c_hdr = ctrl[1] as usize;
    let c_entry = ctrl[2] as usize;
    let c_cnt = ctrl[3] as usize;
    let sampling_ms = rd16(ctrl, 4);
    if c_ver != 0x10 || c_hdr != 6 || c_entry != 0x23 || c_cnt == 0 || sampling_ms == 0 {
        return status::NOT_SUPPORTED;
    }
    if c_hdr + c_cnt * c_entry > ctrl.len() {
        return status::NOT_SUPPORTED;
    }
    wr16(params, OFF_SAMPLING_PERIOD_MS, sampling_ms);
    for i in 0..c_cnt {
        let off = c_hdr + i * c_entry;
        let flags0 = ctrl[off];
        let sampling_multi = rd16(ctrl, off + 1);
        let filter_params = rd32(ctrl, off + 3);
        let param5 = rd32(ctrl, off + 27);
        match flags0 & 0xf {
            1 => {
                wr16(params, OFF_SAMPLING_MULTI, sampling_multi);
                let ftype = (filter_params & 0xff) as u8;
                params[OFF_FILTER_TYPE] = ftype;
                wr16(
                    params,
                    OFF_FILTER_RESERVED,
                    ((filter_params >> 16) & 0xffff) as u16,
                );
                params[OFF_FILTER_PARAM] = match ftype {
                    FILTER_TYPE_EWMA | FILTER_TYPE_MOVING_MAX => {
                        ((filter_params >> 8) & 0xff) as u8
                    }
                    _ => ((filter_params >> 8) & 0xff) as u8,
                };
                params[OFF_IS_BOOST_CONTROLLER] = 1;
                wr16(params, OFF_INC_RATIO, (param5 & 0xffff) as u16);
                wr16(params, OFF_DEC_RATIO, ((param5 >> 16) & 0xffff) as u16);
                params[OFF_SUPPORT_BATT] = 0;
            }
            2 => {
                wr16(params, OFF_SAMPLING_MULTI, DEFAULT_SAMPLING_MULTIPLIER);
                params[OFF_FILTER_TYPE] = FILTER_TYPE_EWMA;
                params[OFF_FILTER_PARAM] = 0;
                params[OFF_IS_BOOST_CONTROLLER] = 0;
                wr16(params, OFF_INC_RATIO, 0);
                wr16(params, OFF_DEC_RATIO, 0);
                params[OFF_SUPPORT_BATT] = 0;
            }
            _ => {}
        }
    }
    params[OFF_VERSION] = c_ver;
    status::OK
}

#[inline(never)]
fn handle_dc_system_power_limits_2x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    const MAX_BUF: usize = 4 + 8 * 0x11; // 140 bytes
    {
        let (in_buf, out_buf) = acpi.work_bufs();
        zero_buf(&mut in_buf[..MAX_BUF]);
        zero_buf(&mut out_buf[..MAX_BUF]);
    }
    let Ok(n) = acpi.dsm(
        NVPCF_REV_2X,
        DSM_2X_FUNC_GET_DC_SYSTEM_POWER_LIMITS_TABLE,
        MAX_BUF,
        MAX_BUF,
    ) else {
        return status::NOT_SUPPORTED;
    };
    let buf = acpi.work_bufs().1;
    if !(4..=MAX_BUF).contains(&n) {
        return status::INVALID_STATE;
    }
    let version = buf[0];
    let header_size = buf[1] as usize;
    let entry_size = buf[2] as usize;
    let entry_count = buf[3] as usize;

    params[OFF_IS_TSP_SUPPORTED] = u8::from(version >= 0x20);
    params[OFF_SYS_PWR_LIMITS_VERSION] = version;
    wr32(params, OFF_TYPE, SYSPWRLIMIT_TYPE_BASE);

    match version {
        0x10 => {
            if header_size != 4
                || entry_size != 0x11
                || entry_count == 0
                || entry_count > 8
                || entry_count > SYS_PWR_MAX_ENTRIES
                || n < header_size + entry_count * entry_size
            {
                return status::INVALID_STATE;
            }
            for i in 0..entry_count {
                let s = header_size + i * entry_size;
                let d = OFF_SYS_PWR_GET_INFO + i * SYS_PWR_ENTRY_STRIDE;
                params[d] = buf[s];
                wr32(params, d + 0x04, rd32(buf, s + 1));
                wr32(params, d + 0x08, rd32(buf, s + 5));
                wr32(params, d + 0x0c, rd32(buf, s + 9));
                wr32(params, d + 0x10, rd32(buf, s + 13));
                wr32(params, d + 0x14, 0);
            }
            wr32(params, OFF_SYS_PWR_INDEX, entry_count as u32);
        }
        0x20 => {
            if header_size != 4
                || entry_size != 0x09
                || entry_count == 0
                || entry_count > 8
                || entry_count > SYS_PWR_MAX_ENTRIES
                || n < header_size + entry_count * entry_size
            {
                return status::INVALID_STATE;
            }
            for i in 0..entry_count {
                let s = header_size + i * entry_size;
                let d = OFF_SYS_PWR_GET_INFO + i * SYS_PWR_ENTRY_STRIDE;
                params[d] = buf[s];
                wr32(params, d + 0x04, rd32(buf, s + 1));
                wr32(params, d + 0x08, 0);
                wr32(params, d + 0x0c, 0);
                wr32(params, d + 0x10, u32::MAX);
                wr32(params, d + 0x14, rd32(buf, s + 5));
            }
            wr32(params, OFF_SYS_PWR_INDEX, entry_count as u32);
        }
        _ => return status::INVALID_STATE,
    }

    let mut prev = 99u8;
    for i in 0..entry_count {
        let soc = params[OFF_SYS_PWR_GET_INFO + i * SYS_PWR_ENTRY_STRIDE];
        if i == 0 {
            if soc != 100 {
                return status::INVALID_STATE;
            }
        } else if soc >= prev {
            return status::INVALID_STATE;
        }
        prev = soc;
    }
    status::OK
}

#[inline(never)]
fn handle_cpu_tdp_control_2x(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    let cpu_tdp = rd32(params, OFF_CPU_TDP_MW);
    {
        let (buf, out) = acpi.work_bufs();
        zero_buf(&mut buf[..7]);
        zero_buf(&mut out[..7]);
        buf[0] = 0x10;
        buf[1] = 3;
        buf[2] = 4;
        wr32(buf, 3, cpu_tdp);
    }
    match acpi.dsm(NVPCF_REV_2X, DSM_2X_FUNC_CPU_TDP_LIMIT_CONTROL, 7, 7) {
        Ok(_) => status::OK,
        Err(_) => status::NOT_SUPPORTED,
    }
}

/// Handles `NV0000_CTRL_CMD_SYSTEM_NVPCF_GET_POWER_MODE_INFO` (`0x0000_013b`).
#[inline(never)]
pub fn handle_nvpcf_get_power_mode_info(acpi: &mut impl NvpcfAcpi, params: &mut [u8]) -> NvStatus {
    if params.len() < SIZE_580_NVPCF {
        return status::INVALID_PARAM_STRUCT;
    }
    let nvpcf_func = rd32(params, OFF_NVPCF_FUNC);
    let sub_func = rd32(params, OFF_SUB_FUNC);

    if nvpcf_func == ACPI_DSM_FUNCTION_NVPCF_3X {
        if sub_func == 0 {
            {
                let (in_buf, out_buf) = acpi.work_bufs();
                zero_buf(&mut in_buf[..4]);
                zero_buf(&mut out_buf[..4]);
            }
            if let Ok(n) = acpi.dsm(NVPCF_REV_3X, 0, 4, 4) {
                if n >= 4 {
                    wr32(params, OFF_SUPPORTED_FUNCS, rd32(acpi.work_bufs().1, 0));
                    return status::OK;
                }
            }
        }
        return status::NOT_SUPPORTED;
    }

    match sub_func {
        CASE_1X_GET_SUPPORTED => {
            handle_supported(acpi, NVPCF_REV_1X, DSM_1X_FUNC_GET_SUPPORTED, params)
        }
        CASE_2X_GET_SUPPORTED => {
            handle_supported(acpi, NVPCF_REV_2X, DSM_2X_FUNC_GET_SUPPORTED, params)
        }
        CASE_1X_GET_DYNAMIC => handle_dynamic_1x(acpi, params),
        CASE_2X_GET_DYNAMIC => handle_dynamic_2x(acpi, params),
        CASE_2X_GET_STATIC => handle_static_2x(acpi, params),
        CASE_2X_GET_DC_SYSTEM_POWER_LIMITS => handle_dc_system_power_limits_2x(acpi, params),
        CASE_2X_CPU_TDP_LIMIT_CONTROL => handle_cpu_tdp_control_2x(acpi, params),
        CASE_1X_GET_STATIC => handle_static_1x(acpi, params),
        _ => status::NOT_SUPPORTED,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    struct MockAcpi {
        replies: BTreeMap<(u32, u32), Result<Vec<u8>, u32>>,
        last_in: Option<(u32, u32, Vec<u8>)>,
        work_in: [u8; 256],
        work_out: [u8; 256],
    }

    impl MockAcpi {
        fn new() -> Self {
            Self {
                replies: BTreeMap::new(),
                last_in: None,
                work_in: [0u8; 256],
                work_out: [0u8; 256],
            }
        }
        fn insert(&mut self, rev: u32, subfunc: u32, res: Result<Vec<u8>, u32>) {
            self.replies.insert((rev, subfunc), res);
        }
    }

    impl NvpcfAcpi for MockAcpi {
        fn work_bufs(&mut self) -> (&mut [u8; 256], &mut [u8; 256]) {
            (&mut self.work_in, &mut self.work_out)
        }

        fn dsm(
            &mut self,
            rev: u32,
            subfunc: u32,
            in_len: usize,
            out_max: usize,
        ) -> Result<usize, u32> {
            self.last_in = Some((rev, subfunc, self.work_in[..in_len].to_vec()));
            match self.replies.get(&(rev, subfunc)) {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(out_max).min(self.work_out.len());
                    self.work_out[..n].copy_from_slice(&bytes[..n]);
                    Ok(bytes.len())
                }
                Some(Err(st)) => Err(*st),
                None => Err(status::NOT_SUPPORTED.0),
            }
        }
    }

    fn append_twos_complement_checksum(mut data: Vec<u8>) -> Vec<u8> {
        let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        data.push((!sum).wrapping_add(1));
        data
    }

    #[test]
    fn checksum_validation_accepts_good_and_rejects_bad() {
        let good = append_twos_complement_checksum(vec![0x20, 0x03, 0x01, 0x00]);
        assert!(validate_static_checksum(&good));
        let mut bad = good.clone();
        bad[3] ^= 1;
        assert!(!validate_static_checksum(&bad));
        assert!(!validate_static_checksum(&[0]));
    }

    #[test]
    fn dsm_3x_returns_not_supported_when_bios_lacks_rev_3x() {
        let mut acpi = MockAcpi::new();
        let mut params = vec![0u8; SIZE_620_NVPCF];
        wr32(&mut params, OFF_NVPCF_FUNC, ACPI_DSM_FUNCTION_NVPCF_3X);
        wr32(&mut params, OFF_SUB_FUNC, 0);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::NOT_SUPPORTED
        );
    }

    #[test]
    fn static_v25_and_dynamic_2x_parse_signed_offsets_and_units() {
        let mut acpi = MockAcpi::new();
        // 2x get_supported: bit 0 + bit 1 + bit 2 + bit 8 + bit 9 = 0x307
        acpi.insert(
            NVPCF_REV_2X,
            DSM_2X_FUNC_GET_SUPPORTED,
            Ok(0x307u32.to_le_bytes().to_vec()),
        );

        // sysdev 2.0 (hdr 3, common 1: Intel=0 | NV=0 -> 0x00), controller v2.5 (hdr 4, entry 5, count 1)
        // flags0: class=1 (PPAB); param0: bSupportBatt=1 | cpuTdpType=1 (bit1 => 0x02) -> 0x03
        let static_tbl = append_twos_complement_checksum(vec![
            0x20, 0x03, 0x01, 0x00, // sysdev 2.0 + common
            0x25, 0x04, 0x05, 0x01, // controller v2.5
            0x01, 0x03, 0x00, 0x00, 0x00, // entry 0
        ]);
        acpi.insert(
            NVPCF_REV_2X,
            DSM_2X_FUNC_GET_STATIC_CONFIG_TABLES,
            Ok(static_tbl),
        );

        // Dynamic 2x reply for v2.5: header 5 B, common 16 B, 1 entry 28 B = 49 B
        let mut dyn_reply = vec![0u8; 49];
        dyn_reply[0..5].copy_from_slice(&[0x25, 5, 16, 28, 1]);
        // common.param0: ctgp_ac = +40 * 125mW = +5000 mW -> 0x0028 in low 16
        wr32(&mut dyn_reply, 5, 40u32);
        // entry.param0: idx=0, disable_ac=0, disable_dc=1 (bit 9) -> 0x200
        wr32(&mut dyn_reply, 21, 0x200);
        // entry.param1: targetTppOffset = +280 * 125mW = +35000 mW
        wr32(&mut dyn_reply, 25, 280u32);
        // entry.param2: maxOutputOffset = +280 * 125mW = +35000 mW (+35W above 90W -> 125W!)
        wr32(&mut dyn_reply, 29, 280u32);
        // entry.param3: minOutputOffset = -80 * 125mW = -10000 mW (0xffb0 signed16)
        wr32(&mut dyn_reply, 33, (-80i16 as u16) as u32);
        wr32(&mut dyn_reply, 37, 25_000); // dcRosReserveOverride
        wr32(&mut dyn_reply, 41, 4_000); // dcTspLong
        wr32(&mut dyn_reply, 45, 5_500); // dcTspShort
        acpi.insert(NVPCF_REV_2X, DSM_2X_FUNC_GET_DYNAMIC_PARAMS, Ok(dyn_reply));

        let mut params = vec![0u8; SIZE_620_NVPCF];
        wr32(&mut params, OFF_SUB_FUNC, CASE_2X_GET_SUPPORTED);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        assert_eq!(rd32(&params, OFF_SUPPORTED_FUNCS), 0x307);

        wr32(&mut params, OFF_SUB_FUNC, CASE_2X_GET_STATIC);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        assert_eq!(params[OFF_VERSION], 0x25);
        assert_eq!(rd16(&params, OFF_SAMPLING_PERIOD_MS), 100);
        assert_eq!(params[OFF_IS_BOOST_CONTROLLER], 1);
        assert_eq!(params[OFF_SUPPORT_BATT], 1);
        assert_eq!(rd32(&params, OFF_CPU_TDP_CONTROL_TYPE), 1);

        wr32(&mut params, OFF_SUB_FUNC, CASE_2X_GET_DYNAMIC);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        assert_eq!(params[OFF_ENABLE_FOR_AC], 1);
        assert_eq!(params[OFF_ENABLE_FOR_DC], 0);
        assert_eq!(rd32(&params, OFF_CTGP_OFFSET_MW) as i32, 5_000);
        assert_eq!(rd32(&params, OFF_MAX_OUTPUT_OFFSET_MW) as i32, 35_000);
        assert_eq!(rd32(&params, OFF_MIN_OUTPUT_OFFSET_MW) as i32, -10_000);
        assert_eq!(rd32(&params, OFF_DC_ROS_RESERVE_MW), 25_000);
        assert_eq!(rd32(&params, OFF_DC_TSP_LONG_MA), 4_000);
        assert_eq!(rd32(&params, OFF_DC_TSP_SHORT_MA), 5_500);
    }

    #[test]
    fn static_v20_and_dc_system_power_limits_and_tdp_control() {
        let mut acpi = MockAcpi::new();
        // v2.0 controller static table: hdr 5 B + common 2 B (100ms) + 1 entry 15 B = 22 B
        let mut raw = vec![0x20, 0x03, 0x01, 0x10]; // sysdev: AMD(1), NV(0<<4) => 0x01? wait gpu=0 cpu=1 -> 1
        raw[3] = 0x01;
        raw.extend_from_slice(&[0x20, 5, 2, 15, 1, 100, 0]);
        // entry: flags0=1 (PPAB), mult=2, filter=EWMA(0) | weight=200<<8, param0=inc(3000)|dec(3500<<16), param1=1
        raw.push(1);
        raw.extend_from_slice(&2u16.to_le_bytes());
        raw.extend_from_slice(&(200u32 << 8).to_le_bytes());
        raw.extend_from_slice(&(3000u32 | (3500u32 << 16)).to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        acpi.insert(
            NVPCF_REV_2X,
            DSM_2X_FUNC_GET_STATIC_CONFIG_TABLES,
            Ok(append_twos_complement_checksum(raw)),
        );

        let mut params = vec![0u8; SIZE_620_NVPCF];
        wr32(&mut params, OFF_SUB_FUNC, CASE_2X_GET_STATIC);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        assert_eq!(params[OFF_CPU_TYPE], 1);
        assert_eq!(params[OFF_VERSION], 0x20);
        assert_eq!(rd16(&params, OFF_SAMPLING_MULTI), 2);
        assert_eq!(params[OFF_FILTER_PARAM], 200);
        assert_eq!(rd16(&params, OFF_INC_RATIO), 3000);
        assert_eq!(rd16(&params, OFF_DEC_RATIO), 3500);

        // DC sys power limits v2.0 (2 entries, 100% then 30%)
        let mut dc = vec![0x20, 4, 9, 2];
        dc.push(100);
        dc.extend_from_slice(&5000u32.to_le_bytes());
        dc.extend_from_slice(&7000u32.to_le_bytes());
        dc.push(30);
        dc.extend_from_slice(&3500u32.to_le_bytes());
        dc.extend_from_slice(&4500u32.to_le_bytes());
        acpi.insert(
            NVPCF_REV_2X,
            DSM_2X_FUNC_GET_DC_SYSTEM_POWER_LIMITS_TABLE,
            Ok(dc),
        );
        wr32(
            &mut params,
            OFF_SUB_FUNC,
            CASE_2X_GET_DC_SYSTEM_POWER_LIMITS,
        );
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        assert_eq!(params[OFF_IS_TSP_SUPPORTED], 1);
        assert_eq!(rd32(&params, OFF_SYS_PWR_INDEX), 2);
        assert_eq!(params[OFF_SYS_PWR_GET_INFO], 100);
        assert_eq!(rd32(&params, OFF_SYS_PWR_GET_INFO + 4), 5000);
        assert_eq!(rd32(&params, OFF_SYS_PWR_GET_INFO + 0x14), 7000);
        assert_eq!(params[OFF_SYS_PWR_GET_INFO + 24], 30);

        // CPU TDP control
        acpi.insert(
            NVPCF_REV_2X,
            DSM_2X_FUNC_CPU_TDP_LIMIT_CONTROL,
            Ok(vec![0; 4]),
        );
        wr32(&mut params, OFF_SUB_FUNC, CASE_2X_CPU_TDP_LIMIT_CONTROL);
        wr32(&mut params, OFF_CPU_TDP_MW, 45_000);
        assert_eq!(
            handle_nvpcf_get_power_mode_info(&mut acpi, &mut params),
            status::OK
        );
        let (_, _, sent) = acpi.last_in.as_ref().unwrap();
        assert_eq!(sent, &[0x10, 3, 4, 0xc8, 0xaf, 0x00, 0x00]);
    }
}
