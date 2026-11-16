#!/usr/bin/env python3
"""Fixtures for scripts/compile-ceiling-test.sh: small component binaries that are expensive to compile.

Usage: compile_ceiling_shapes.py <shape> <out-file> [seed]

Each shape is a core module wrapped in a component, built by hand (no toolchain). `seed` changes the bytes
(and so the sha256) without changing the cost. Sizes are what this generator writes; the cost figures are
from the compile-limits review's measurements (peak compile memory with the pre-limit host, serial).

  tbl_100x1    1.5 KB  100 funcref tables of 1,048,576 entries, one element each at the far end   ~1.4 GiB
  img_100x1    2.0 KB  100 memories of 16 MiB, one data byte at each end of each                  ~3.2 GiB
  live_16k_64k 544 KB  16,000 values held live across 64,000 empty blocks in one function         ~1.2 GiB, ~50 s
  plive_12     4.1 MB  twelve live_10k_40k functions in one module                                ~4.9 GiB, >60 s
  verb_live_4k 136 KB  a verb (it exports `invoke`) whose module also holds one unreachable function that keeps 4,000
                       values live across 16,000 blocks: compiles in about 2 s under a 1024 MiB ceiling and breaches 128 MiB
                       ("verb_live_6k": 6,000 and 24,000, 204 KB, about 4.5 s). The only shape here a deploy stores.
  honest       <1 KB   an empty component plus a custom section named by the seed
  padded       ~130 MB charged  a real verb (the file named by CEILING_BASE) plus one unused core module of `seed`
                        distinct 16-parameter types; the seed is the pad count, not a byte changer

The remaining shapes of the review (impn, hide, a2slu, ms24 and the demo-embedded variants) need component-model
constructs (instantiation and canonical-ABI trees) that this generator does not build.
"""
import sys


def leb(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def sleb(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if (n == 0 and not b & 0x40) or (n == -1 and b & 0x40):
            out.append(b)
            return bytes(out)
        out.append(b | 0x80)


def section(sid, body):
    return bytes([sid]) + leb(len(body)) + body


def vec(items):
    return leb(len(items)) + b"".join(items)


def core_module(sections):
    return b"\0asm\x01\0\0\0" + b"".join(sections)


def component(mod, seed):
    body = b"\0asm\x0d\0\x01\0"
    if seed:
        name = b"seed%d" % seed
        body += section(0, leb(len(name)) + name)
    return body + section(1, mod)


def one_func_types():
    return section(1, vec([b"\x60\x00\x00"])), section(3, vec([b"\x00"])), section(10, vec([leb(2) + b"\x00\x0b"]))


def tbl(n, seed):
    t, f, c = one_func_types()
    tables = section(4, vec([b"\x70\x00" + leb(1048576)] * n))
    elems = section(9, vec([b"\x02" + leb(i) + b"\x41" + sleb(1048575) + b"\x0b\x00" + vec([b"\x00"]) for i in range(n)]))
    return component(core_module([t, f, tables, elems, c]), seed)


def img(n, seed):
    t, f, c = one_func_types()
    mems = section(5, vec([b"\x00" + leb(256)] * n))
    data = []
    for i in range(n):
        for off in (0, 16 * 1024 * 1024 - 1):
            data.append(b"\x02" + leb(i) + b"\x41" + sleb(off) + b"\x0b" + vec([b"\x01"]))
    return component(core_module([t, f, mems, c, section(11, vec(data))]), seed)


def live_body(loads, blocks):
    b = b"\x00"  # no locals
    b += b"\x20\x00\x28\x02\x00" * loads  # local.get 0; i32.load
    b += b"\x02\x40\x20\x00\x0d\x00\x0b" * blocks  # block; local.get 0; br_if 0; end
    b += b"\x1a" * loads  # drop
    return b + b"\x0b"


def live(funcs, loads, blocks, seed):
    ty = section(1, vec([b"\x60\x01\x7f\x00"]))
    fn = section(3, vec([b"\x00"] * funcs))
    mem = section(5, vec([b"\x00\x01"]))
    bodies = [live_body(loads, blocks + seed if i == 0 else blocks) for i in range(funcs)]
    code = section(10, vec([leb(len(b)) + b for b in bodies]))
    return component(core_module([ty, fn, mem, code]), 0)


# The canonical-ABI frame of a verb whose core module is `(memory 1)`, `realloc`, and `invoke` returning 0: the bytes after
# the core module section of a component built from that text. Only the core module varies between shapes.
VERB_TAIL = bytes.fromhex(
    "020401000000071201720204636f646573076d657373616765730b16010010696e766f636174696f6e2d6572726f72030000071504707d707d6a"
    "01030101400105696e7075740200040623030000010006696e766f6b6500020100066d656d6f727900000100077265616c6c6f63080a010000"
    "000203000401050b0c010006696e766f6b6501000000330e636f6d706f6e656e742d6e616d65010800110100036472760106001201000164"
    "011003030004657272300103657272050166"
)


def verb_live(loads, blocks, seed):
    # funcs: 0 realloc, 1 the live function (not exported), 2 invoke
    ty = section(1, vec([b"\x60\x04\x7f\x7f\x7f\x7f\x01\x7f", b"\x60\x01\x7f\x00", b"\x60\x02\x7f\x7f\x01\x7f"]))
    fn = section(3, vec([b"\x00", b"\x01", b"\x02"]))
    mem = section(5, vec([b"\x00\x01"]))
    exp = section(7, vec([leb(6) + b"memory\x02\x00", leb(7) + b"realloc\x00\x00", leb(6) + b"invoke\x00\x02"]))
    trivial = leb(4) + b"\x00\x41\x00\x0b"
    body = live_body(loads, blocks + seed)
    code = section(10, vec([trivial, leb(len(body)) + body, trivial]))
    mod = core_module([ty, fn, mem, exp, code])
    return b"\0asm\x0d\0\x01\0" + section(1, mod) + VERB_TAIL


def honest(seed):
    return component(core_module([]), seed + 1)


def padded(count):
    """The component in $CEILING_BASE with one unused core module of `count` distinct 16-parameter types."""
    import os
    base = open(os.environ["CEILING_BASE"], "rb").read()
    def ty(i):
        params = bytes(0x7F if (i >> b) & 1 else 0x7E for b in range(16))
        return b"\x60" + leb(16) + params + b"\x00"
    mod = core_module([section(1, vec([ty(i) for i in range(count)]))])
    return base + section(1, mod)


SHAPES = {
    "padded": padded,
    "tbl_100x1": lambda s: tbl(100, s),
    "img_100x1": lambda s: img(100, s),
    "live_16k_64k": lambda s: live(1, 16000, 64000, s),
    "plive_12": lambda s: live(12, 10000, 40000, s),
    "verb_live_4k": lambda s: verb_live(4000, 16000, s),
    "verb_live_6k": lambda s: verb_live(6000, 24000, s),
    "honest": honest,
}

if __name__ == "__main__":
    if len(sys.argv) < 3 or sys.argv[1] not in SHAPES:
        sys.exit("usage: compile_ceiling_shapes.py {%s} <out-file> [seed]" % "|".join(SHAPES))
    data = SHAPES[sys.argv[1]](int(sys.argv[3]) if len(sys.argv) > 3 else 0)
    with open(sys.argv[2], "wb") as f:
        f.write(data)
