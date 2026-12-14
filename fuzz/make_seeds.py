#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
# This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
# If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Copyright (C) 2026 Julian A. Loy.
"""Writes the hand-made seeds of the two writer targets into fuzz/seeds/.

udf_write: sparable volumes (volume bytes 3 and 4: CD-RW and DVD-RW packets).
udf_append: one undamaged list per write-once image and one damaged one.
The operation bytes are a starting shape, not exact: udf_append reads the
"pick" byte only when the tree has a name to pick (never on the blank write-once
images), so the fixed layouts drift by one byte; the fuzzer mutates them anyway.
Run from the crate root: python3 fuzz/make_seeds.py
"""
import os


def w_op(kind, a, b, name, lk, extra=()):
    return bytes([kind, a, b, name, lk, *extra])


def a_op(kind, folder, other, name, pick, lk, extra=()):
    return bytes([kind, folder, other, name, pick, lk, *extra])


os.makedirs("fuzz/seeds/udf_write", exist_ok=True)
for vol, tag in ((3, "cdrw"), (4, "dvdrw")):
    ops = b"".join([w_op(1, 0, 0, 2, 0), w_op(0, 0, 0, 3, 2, [200]), w_op(0, 1, 0, 0, 3, [0x20, 0x01]),
                    w_op(4, 2, 0, 0, 2, [90]), w_op(3, 2, 1, 1, 0), w_op(2, 1, 0, 0, 0), w_op(0, 0, 0, 1, 1)])
    open(f"fuzz/seeds/udf_write/sparable-{tag}", "wb").write(bytes([vol, 0]) + ops)

os.makedirs("fuzz/seeds/udf_append", exist_ok=True)
mixed = b"".join([a_op(1, 0, 0, 2, 0, 0), a_op(0, 0, 0, 0, 0, 2, [100]), a_op(0, 1, 0, 3, 0, 3, [0x10, 0x04]),
                  a_op(4, 0, 0, 0, 0, 2, [50]), a_op(3, 0, 1, 5, 1, 0), a_op(2, 0, 0, 0, 0, 0), a_op(0, 0, 0, 1, 0, 1)])
for v in range(5):
    open(f"fuzz/seeds/udf_append/mixed-{v}", "wb").write(bytes([v, 0]) + mixed)
open("fuzz/seeds/udf_append/empty", "wb").write(bytes([0, 0]))
open("fuzz/seeds/udf_append/create-only", "wb").write(
    bytes([2, 0]) + a_op(0, 0, 0, 0, 0, 2, [200]) + a_op(0, 0, 0, 1, 0, 3, [0, 2]))
open("fuzz/seeds/udf_append/damage-0", "wb").write(bytes([1, 2, 3, 0, 17, 0, 0x01, 1, 5, 0, 3, 0, 0x80, 0]) + mixed)
