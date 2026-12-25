#!/usr/bin/env python3
"""Execute the original PMU C20 cache-type selection and DMA-base bind.

Original code executed (580.178.04 nv-kernel.o_binary, hash-pinned by
tools/_acr_elf_harness.py):

  _nv052273rm   C20+0x84 from GPU+0x429, GPU+0x914, GPU+0x252c.
  _nv052295rm   C20+0x84 override (InitLocked: mode 0 when GPU+0x916 is
                clear and GPU+0x998 is set; mode 3 demotes to 2 when
                GPU+0x53fe is set).
  _nv052270rm   instance-block descriptor: +0x50/+0x68/+0x6c = 0x1000
                (_nv052299rm), +0x60 from C20+0x84, +0x58 from the
                surface allocation, stored at C20+0x88.
  _nv052272rm   0x10a054 from descriptor +0x58 (via _nv043721rm >> 12)
                and the cache bits for descriptor +0x60, then the
                indirect calls at C20+0x50 and C20+0x58.

Fixture-supplied leaf services only: descriptor creation
(_nv052603rm), surface allocation (_nv052601rm), zero fill
(_nv044030rm, which also records the memdesc handle into +0x58),
registry/class lookups (_nv049086rm, _nv005245rm, identity cast),
bus-address query (_nv043721rm), register read/write
(_nv053907rm/_nv053912rm), gating (_nv056220rm), diagnostics
(_nv046747rm), and the two indirect callbacks, which record their
arguments and return 0. The GP104 expectation: GPU+0x914 clear gives
C20+0x84 = 3, descriptor +0x60 = 0x100000001, cache bits 0x30000000.
No hardware is involved.
"""
import argparse
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _acr_elf_harness import (  # noqa: E402
    AcrUnicornHarness,
    GPU,
    STUB,
    discover_rm_object,
    load_relocated_rm_object,
)

MEMDESC = 0x7F00_0000  # bus address the allocation fixture records in +0x58
PMU_OBJ = GPU + 0x4000
FALCON_PTR = GPU + 0x5000
FALCON = GPU + 0x6000
C20 = GPU + 0x8000  # the PMU+0xc20 slot address passed to the binders
DESC = GPU + 0x9000  # the instance-block descriptor _nv052603rm creates
RECORD = GPU + 0xA000  # indirect-callback argument records
CHIP = GPU + 0xB000


def require(condition, detail=None):
    if not condition:
        raise SystemExit(f"FAIL: {detail!r}")


def q(h, addr, value):
    h.uc.mem_write(addr, struct.pack("<Q", value))


def d(h, addr, value):
    h.uc.mem_write(addr, struct.pack("<I", value & 0xFFFFFFFF))


def b(h, addr, value):
    h.uc.mem_write(addr, bytes([value & 0xFF]))


def rq(h, addr):
    return struct.unpack("<Q", h.uc.mem_read(addr, 8))[0]


def rd(h, addr):
    return struct.unpack("<I", h.uc.mem_read(addr, 4))[0]


def rb(h, addr):
    return h.uc.mem_read(addr, 1)[0]


def stub_record(h, addr, tag):
    """Record rdi/rsi/rdx at RECORD+tag*0x18 and return 0."""
    base = RECORD + tag * 0x18
    code = (
        b"\x48\xb8" + struct.pack("<Q", base)  # mov rax, base
        + b"\x89\x38"  # mov [rax], edi
        + b"\x48\x83\xc0\x08"  # add rax, 8
        + b"\x89\x30"  # mov [rax], esi
        + b"\x48\x83\xc0\x08"  # add rax, 8
        + b"\x89\x10"  # mov [rax], edx
        + b"\x31\xc0"  # xor eax, eax
        + b"\xc3"  # ret
    )
    h.uc.mem_write(addr, code)
    return addr


class C20Harness(AcrUnicornHarness):
    def __init__(self, loaded):
        super().__init__(loaded)
        self.custom = {
            TEXT + self.defined[name]: name
            for name in (
                "_nv052603rm",
                "_nv052601rm",
                "_nv044030rm",
                "_nv049086rm",
                "_nv005245rm",
                "_nv043721rm",
                "_nv053907rm",
                "_nv053912rm",
                "_nv056220rm",
                "_nv046747rm",
            )
            for TEXT in (0x10000000,)
        }
        self.reg_writes = []
        self.events = []

    def _on_code(self, emu, address, size, user):
        name = self.custom.get(address)
        if name is None:
            super()._on_code(emu, address, size, user)
            return
        x86 = self.x86
        if name == "_nv052603rm":
            # *(rdx) = DESC; return 0
            emu.mem_write(
                emu.reg_read(x86.UC_X86_REG_RDX), struct.pack("<Q", DESC)
            )
            self.events.append("create")
        elif name == "_nv052601rm":
            self.events.append("alloc-init")
        elif name == "_nv044030rm":
            # The original zero-fills the surface behind the handle the
            # creator stored in desc+0x58; the bind reads the handle
            # back from that slot, so record the fixture memdesc there.
            emu.mem_write(DESC + 0x58, struct.pack("<Q", MEMDESC))
            self.events.append("zero-fill")
        elif name == "_nv049086rm":
            # The class lookup's cast (_nv005245rm, identity here) reads
            # its flags from the object passed in, so return that object.
            self._ret(emu.reg_read(x86.UC_X86_REG_RDI))
            return
        elif name == "_nv005245rm":
            self._ret(emu.reg_read(x86.UC_X86_REG_RDI))
            return
        elif name == "_nv043721rm":
            self._ret(MEMDESC)
            return
        elif name == "_nv053907rm":
            self._ret(0)
            return
        elif name == "_nv053912rm":
            reg = emu.reg_read(x86.UC_X86_REG_RCX)
            value = emu.reg_read(x86.UC_X86_REG_R8)
            self.reg_writes.append((reg, value & 0xFFFFFFFF))
            self.events.append(f"reg:{reg:x}={value & 0xFFFFFFFF:x}")
        elif name == "_nv056220rm":
            self.events.append("gate")
        elif name == "_nv046747rm":
            self.events.append("diag")
        self._ret(0)


def setup(h):
    h.uc.mem_write(GPU, bytes(0x10000))
    q(h, GPU + 0x2120, PMU_OBJ)  # PMU pointer checked by _nv052272rm
    q(h, PMU_OBJ + 0x200, FALCON_PTR)
    q(h, FALCON_PTR + 0x18, FALCON)
    q(h, GPU + 0x1F48, GPU + 0xC000)  # gating object: +0x338 clear
    b(h, GPU + 0x998, 0)
    b(h, FALCON + 0x3AF, 1)  # enables already set: skip the 0x48/0x90 path
    # Indirect callbacks at C20+0x50 (+0xc70) and C20+0x58 (+0xc78).
    q(h, C20 + 0x50, stub_record(h, STUB + 0x2000, 0))
    q(h, C20 + 0x58, stub_record(h, STUB + 0x2100, 1))
    b(h, GPU + 0x4DE4, 0)  # direct 0x10a054 branch off: via the +0x50 call
    b(h, C20 + 0x80, 0)


def test_052273(h):
    cases = [
        # (gpu_429, gpu_914, gpu_252c, expected C20+0x84)
        (1, 0, 0, 0),
        (0, 0, 0, 3),
        (0, 1, 0, 2),
        (0, 1, 7, 3),
        (0, 0, 7, 3),
        (1, 1, 7, 0),
    ]
    for gpu_429, gpu_914, gpu_252c, expected in cases:
        b(h, GPU + 0x429, gpu_429)
        b(h, GPU + 0x914, gpu_914)
        d(h, GPU + 0x252C, gpu_252c)
        require(h.call("_nv052273rm", [C20, GPU]) == 0)
        got = rd(h, C20 + 0x84)
        print(f"_nv052273rm 429={gpu_429} 914={gpu_914} 252c={gpu_252c} -> +0x84={got}")
        require(got == expected, (gpu_429, gpu_914, gpu_252c, got, expected))


def test_052295(h):
    b(h, GPU + 0x53FE, 0)
    for mode, expected in ((0, 0), (2, 2), (3, 3)):
        require(h.call("_nv052295rm", [GPU, C20, mode]) == 0)
        got = rd(h, C20 + 0x84)
        print(f"_nv052295rm mode={mode} -> +0x84={got}")
        require(got == expected)
    b(h, GPU + 0x53FE, 1)
    require(h.call("_nv052295rm", [GPU, C20, 3]) == 0)
    require(rd(h, C20 + 0x84) == 2)
    print("_nv052295rm mode=3 with GPU+0x53fe -> +0x84=2")
    b(h, GPU + 0x53FE, 0)
    for mode in (1, 4):
        require(h.call("_nv052295rm", [GPU, C20, mode]) == 0x40)
        print(f"_nv052295rm mode={mode} -> status 0x40")


def test_052270(h):
    # C20+0x84 -> descriptor fields (the _nv052270rm switch).
    expected = {0: 0x100000002, 2: 1, 3: 0x100000001}
    for c20_84, cache_type in expected.items():
        h.uc.mem_write(DESC, bytes(0x100))
        d(h, C20 + 0x84, c20_84)
        require(h.call("_nv052270rm", [GPU, GPU, C20]) == 0, f"+0x84={c20_84}")
        require(rq(h, C20 + 0x88) == DESC)
        require(rq(h, DESC + 0x50) == 0x1000)
        require(rd(h, DESC + 0x68) == 0x1000)
        require(rd(h, DESC + 0x6C) == 0x1000)
        require(rq(h, DESC + 0x58) == MEMDESC)
        got = rq(h, DESC + 0x60)
        print(f"_nv052270rm +0x84={c20_84} -> desc+0x60={got:#x}")
        require(got == cache_type, (c20_84, got, cache_type))
    d(h, C20 + 0x84, 1)
    h.uc.mem_write(DESC, bytes(0x100))
    require(h.call("_nv052270rm", [GPU, GPU, C20]) == 0x40)
    print("_nv052270rm +0x84=1 -> status 0x40")


def test_052272(h):
    # descriptor +0x60 -> 0x10a054 value (via the +0x50 callback record,
    # GPU+0x4de4 clear) and status.
    page = (MEMDESC >> 12) & 0x0FFFFFFF
    cases = [
        (2, 0x40000000 | page, 0),
        (1, 0x60000000 | page, 0),
        (0x100000001, 0x70000000 | page, 0),
    ]
    for cache_type, expected_word, expected_status in cases:
        h.uc.mem_write(DESC, bytes(0x100))
        q(h, C20 + 0x88, DESC)
        q(h, DESC + 0x58, MEMDESC)
        q(h, DESC + 0x60, cache_type)
        h.reg_writes.clear()
        h.uc.mem_write(RECORD, bytes(0x30))
        status = h.call("_nv052272rm", [GPU, C20])
        # +0x50 callback: rdi=gpu, rsi=c20, rdx=word (RECORD+0x10).
        word = rq(h, RECORD + 0x10)
        print(
            f"_nv052272rm +0x60={cache_type:#x} -> status={status:#x} "
            f"via +0x50 word={word:#x} reg_writes={h.reg_writes}"
        )
        require(status == expected_status)
        require(word == expected_word, (cache_type, word, expected_word))
        require(h.reg_writes == [], h.reg_writes)
        # +0x58 callback called with (gpu, c20).
        require(rq(h, RECORD + 0x18) == GPU and rq(h, RECORD + 0x20) == C20)
    # The first compare is on the low dword: 0x100000002 (the +0x84=0
    # value) matches 2 and binds with cache bits 0.
    h.uc.mem_write(DESC, bytes(0x100))
    q(h, C20 + 0x88, DESC)
    q(h, DESC + 0x58, MEMDESC)
    q(h, DESC + 0x60, 0x100000002)
    h.reg_writes.clear()
    h.uc.mem_write(RECORD, bytes(0x30))
    require(h.call("_nv052272rm", [GPU, C20]) == 0)
    require(rq(h, RECORD + 0x10) == 0x40000000 | page)
    print("_nv052272rm +0x60=0x100000002 -> status 0, cache bits 0")
    # Unmapped cache type -> 0x56, no callback.
    h.uc.mem_write(DESC, bytes(0x100))
    q(h, C20 + 0x88, DESC)
    q(h, DESC + 0x58, MEMDESC)
    q(h, DESC + 0x60, 5)
    h.uc.mem_write(RECORD, bytes(0x30))
    require(h.call("_nv052272rm", [GPU, C20]) == 0x56)
    print("_nv052272rm +0x60=5 -> status 0x56")
    # Null memdesc -> 0x40.
    q(h, DESC + 0x58, 0)
    require(h.call("_nv052272rm", [GPU, C20]) == 0x40)
    print("_nv052272rm +0x58 null -> status 0x40")
    # Direct branch: GPU+0x4de4 set and C20+0x80 set writes 0x10a054.
    b(h, GPU + 0x4DE4, 1)
    b(h, C20 + 0x80, 1)
    h.uc.mem_write(DESC, bytes(0x100))
    q(h, C20 + 0x88, DESC)
    q(h, DESC + 0x58, MEMDESC)
    q(h, DESC + 0x60, 0x100000001)
    h.reg_writes.clear()
    require(h.call("_nv052272rm", [GPU, C20]) == 0)
    print(f"_nv052272rm direct branch reg_writes={h.reg_writes}")
    require((0x10A054, 0x70000000 | page) in h.reg_writes)
    b(h, GPU + 0x4DE4, 0)
    b(h, C20 + 0x80, 0)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--rm-object", default=None)
    args = parser.parse_args()
    loaded = load_relocated_rm_object(discover_rm_object(args.rm_object))
    h = C20Harness(loaded)
    setup(h)
    test_052273(h)
    test_052295(h)
    test_052270(h)
    test_052272(h)
    print("PASS: PMU C20 cache-type selection and DMA-base bind")


if __name__ == "__main__":
    main()
