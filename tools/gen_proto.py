#!/usr/bin/env python3
"""Borg Protocol v2 code generator.

Reads proto/borg_proto_v2.json, validates it (field ids, mandatory lanes, client_cmd_id on mutating
commands, nesting depth, worst-case encoded size against the frame caps of borg_crypto.h) and
writes the C11, Grail, TypeScript, Swift and Kotlin codecs plus shared golden vectors. Output is a
pure function of the schema: `--check` fails when a generated file differs from what is on disk.
The Python codec in this file is the reference implementation the golden vectors come from.
"""
import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCHEMA_PATH = ROOT / "proto" / "borg_proto_v2.json"
GEN = ROOT / "proto" / "gen"

FIXED_WT = {"u8": 0, "bool": 0, "u16": 1, "u32": 2, "i32": 2, "u64": 3}
WT_WIDTH = [1, 2, 4, 8]
LEN = 4
INT_RANGE = {"u8": (0, 0xFF), "u16": (0, 0xFFFF), "u32": (0, 0xFFFFFFFF), "i32": (-(2**31), 2**31 - 1),
             "u64": (0, 2**64 - 1)}
MAX_FIELD_ID = 8191


class SchemaError(Exception):
    pass


class ProtoError(Exception):
    def __init__(self, status):
        super().__init__(status)
        self.status = status


def snake(name):
    return re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", name).lower()


def camel(name):
    head, *rest = name.split("_")
    return head + "".join(p[:1].upper() + p[1:] for p in rest)


def pascal(name):
    return "".join(p[:1].upper() + p[1:].lower() for p in name.split("_"))


class Field:
    def __init__(self, raw, schema):
        self.id = raw["id"]
        self.name = raw["name"]
        self.type = raw["type"]
        self.optional = raw.get("optional", False)
        self.list = raw.get("list", False)
        self.max_count = raw.get("max_count", 0)
        self.max_len = raw.get("max_len")
        self.min_len = raw.get("min_len", 0)
        t = self.type
        m = re.fullmatch(r"\[(\d+)\]u8", t)
        if t in FIXED_WT:
            self.cat = "bool" if t == "bool" else "int"
            self.wt = FIXED_WT[t]
        elif t in schema["enums"]:
            self.cat, self.wt = "enum", 0
        elif t in ("str", "bytes"):
            self.cat, self.wt = t, LEN
        elif m:
            self.cat, self.wt, self.n = "fixed", LEN, int(m.group(1))
        elif t in schema["structs"]:
            self.cat, self.wt = "struct", LEN
        elif t in schema["unions"]:
            self.cat, self.wt = "union", LEN
        else:
            raise SchemaError(f"unknown type {t!r} for field {self.name}")
        self.required = not self.optional and not self.list


class Schema:
    def __init__(self, raw):
        self.raw = raw
        self.wire_version = raw["version"]["wire"]
        lim = raw["wire"]["limits"]
        self.max_message_len = lim["max_message_len"]
        self.bulk_max = lim["bulk_lane_max_message_len"]
        self.max_depth = lim["max_depth"]
        self.status = raw["status_codes"]
        self.enums = raw["enums"]
        self.structs = {n: [Field(f, raw) for f in s["fields"]] for n, s in raw["structs"].items()}
        self.unions = raw["unions"]
        self.messages = raw["messages"]
        self.by_kind = {m["kind"]: m for m in self.messages}
        self.by_type = {m["type"]: m for m in self.messages}
        self.lanes = {n: v for n, v in self.enums["Lane"]["values"]}
        self.validate()

    def validate(self):
        for name, e in self.enums.items():
            vals = [v for _, v in e["values"]]
            names = [n for n, _ in e["values"]]
            if len(set(vals)) != len(vals) or len(set(names)) != len(names) or any(not 0 <= v <= 255 for v in vals):
                raise SchemaError(f"enum {name}: values must be unique u8")
        if self.lanes != {"L0_CONTROL": 0, "L1_FOCUSED": 1, "L2_BG_SUMMARY": 2, "L3_BULK": 3}:
            raise SchemaError("Lane must match BORG_LANE_* in borg_crypto.h")
        for name, fields in self.structs.items():
            ids = [f.id for f in fields]
            if ids != list(range(1, len(fields) + 1)) and (len(set(ids)) != len(ids) or min(ids) < 1):
                raise SchemaError(f"{name}: field ids must be unique and >= 1")
            if max(ids) > 63:
                raise SchemaError(f"{name}: field id > 63 (decoders track presence in a u64)")
            if ids != sorted(ids):
                raise SchemaError(f"{name}: fields must be listed in field id order")
            for f in fields:
                if f.cat in ("str", "bytes") and not f.max_len:
                    raise SchemaError(f"{name}.{f.name}: str/bytes need max_len")
                if f.list and (f.optional or f.max_count < 1 or f.cat == "union"):
                    raise SchemaError(f"{name}.{f.name}: lists need max_count, are never optional or unions")
                if f.min_len and f.cat != "bytes":
                    raise SchemaError(f"{name}.{f.name}: min_len only applies to bytes")
        for name, u in self.unions.items():
            tags = [v["tag"] for v in u["variants"]]
            if len(set(tags)) != len(tags) or not all(1 <= t <= MAX_FIELD_ID for t in tags):
                raise SchemaError(f"union {name}: tags must be unique field ids")
            for v in u["variants"]:
                if v["type"] not in self.structs:
                    raise SchemaError(f"union {name}: variant {v['name']} must be a struct")
        kinds = [m["kind"] for m in self.messages]
        if len(set(kinds)) != len(kinds) or not all(1 <= k <= 255 for k in kinds):
            raise SchemaError("MsgKind values must be unique and 1..255")
        if len(self.by_type) != len(self.messages):
            raise SchemaError("message types must be unique")
        for m in self.messages:
            if m["type"] not in self.structs:
                raise SchemaError(f"message {m['type']} has no struct")
            if m["lane"] not in self.lanes:
                raise SchemaError(f"message {m['type']}: unknown lane {m['lane']}")
            if m["direction"] not in ("client_to_daemon", "daemon_to_client"):
                raise SchemaError(f"message {m['type']}: bad direction")
            first = self.structs[m["type"]][0]
            if m["mutating"] != (first.name == "client_cmd_id" and m["direction"] == "client_to_daemon"):
                raise SchemaError(f"command {m['type']}: mutating commands (and only they) carry client_cmd_id as field 1")
            if m["mutating"] and not (first.id == 1 and first.type == "[16]u8" and first.required):
                raise SchemaError(f"command {m['type']}: client_cmd_id must be required [16]u8 field 1")
            cap = self.bulk_max if self.lanes[m["lane"]] == 3 else self.max_message_len
            size = 2 + self.max_size(m["type"])
            if size > cap:
                raise SchemaError(f"message {m['type']}: worst case {size} bytes exceeds lane cap {cap}")
            if self.depth(m["type"]) > self.max_depth:
                raise SchemaError(f"message {m['type']}: nesting deeper than {self.max_depth}")

    def children(self, name):
        if name in self.unions:
            return [v["type"] for v in self.unions[name]["variants"]]
        return [f.type for f in self.structs[name] if f.cat in ("struct", "union")]

    def depth(self, name, seen=()):
        if name in seen:
            raise SchemaError(f"recursive type {name}")
        return 1 + max([self.depth(c, seen + (name,)) for c in self.children(name)], default=0)

    def max_size(self, name):
        total = 0
        for f in self.structs[name]:
            if f.wt != LEN:
                one = 2 + WT_WIDTH[f.wt]
            elif f.cat in ("str", "bytes"):
                one = 6 + f.max_len
            elif f.cat == "fixed":
                one = 6 + f.n
            elif f.cat == "struct":
                one = 6 + self.max_size(f.type)
            else:
                one = 6 + max(6 + self.max_size(v["type"]) for v in self.unions[f.type]["variants"])
            total += one * (f.max_count if f.list else 1)
        return total

    def ordered_types(self):
        """Structs and unions, dependencies first, in schema order otherwise (deterministic)."""
        out = []

        def visit(n):
            if n in out:
                return
            for c in self.children(n):
                visit(c)
            out.append(n)

        for n in list(self.structs) + list(self.unions):
            visit(n)
        return out

    def closed(self, enum):
        return self.enums[enum].get("closed", False)

    def enum_ok(self, enum, v):
        return not self.closed(enum) or v in [x for _, x in self.enums[enum]["values"]]

    def status_code(self, name):
        return dict(self.status)[name]


def load_schema(path=SCHEMA_PATH):
    return Schema(json.loads(Path(path).read_text()))


# ------------------------------------------------------------------ reference codec

def _key(fid, wt):
    return ((fid << 3) | wt).to_bytes(2, "little")


def _len_field(fid, payload):
    return _key(fid, LEN) + len(payload).to_bytes(4, "little") + payload


def _unknown_fields(fid):
    return (_key(fid, 0) + b"\xaa" + _key(fid + 1, 1) + b"\x01\x02" + _key(fid + 2, 2) + b"\xff" * 4 +
            _key(fid + 3, 3) + bytes(range(8)) + _len_field(fid + 4, b"\x00\xfe\x07"))


def _utf8_ok(s):
    # Python's str may hold lone surrogates; UTF-8 cannot.
    try:
        s.encode("utf-8")
        return True
    except UnicodeEncodeError:
        return False


def encode_struct(sch, name, v, inject=False):
    out = bytearray(_unknown_fields(500) if inject else b"")
    for f in sch.structs[name]:
        x = v.get(f.name)
        if x is None:
            if f.required:
                raise ProtoError("ERR_ARG")
            continue
        items = x if f.list else [x]
        if f.list and len(items) > f.max_count:
            raise ProtoError("ERR_LIMIT")
        for item in items:
            out += _encode_value(sch, f, item, inject)
    if inject:
        out += _unknown_fields(800)
    return bytes(out)


def _encode_value(sch, f, x, inject):
    if f.cat in ("int", "enum"):
        lo, hi = INT_RANGE["u8" if f.cat == "enum" else f.type]
        if isinstance(x, bool) or not isinstance(x, int) or not lo <= x <= hi:
            raise ProtoError("ERR_ARG")
        if f.cat == "enum" and not sch.enum_ok(f.type, x):
            raise ProtoError("ERR_FORMAT")
        return _key(f.id, f.wt) + (x & ((1 << (8 * WT_WIDTH[f.wt])) - 1)).to_bytes(WT_WIDTH[f.wt], "little")
    if f.cat == "bool":
        if not isinstance(x, bool):
            raise ProtoError("ERR_ARG")
        return _key(f.id, 0) + bytes([int(x)])
    if f.cat == "str":
        if not _utf8_ok(x):
            raise ProtoError("ERR_UTF8")
        b = x.encode("utf-8")
        if len(b) > f.max_len:
            raise ProtoError("ERR_LIMIT")
        return _len_field(f.id, b)
    if f.cat == "bytes":
        if len(x) > f.max_len:
            raise ProtoError("ERR_LIMIT")
        if len(x) < f.min_len:
            raise ProtoError("ERR_FORMAT")
        return _len_field(f.id, bytes(x))
    if f.cat == "fixed":
        if len(x) != f.n:
            raise ProtoError("ERR_FORMAT")
        return _len_field(f.id, bytes(x))
    if f.cat == "struct":
        return _len_field(f.id, encode_struct(sch, f.type, x, inject))
    return _len_field(f.id, encode_union(sch, f.type, x, inject))


def encode_union(sch, name, x, inject=False):
    if x["tag"] == "Unknown":
        tag = x["unknown_tag"]
        known = {v["tag"] for v in sch.unions[name]["variants"]}
        if not 1 <= tag <= MAX_FIELD_ID or tag in known:
            raise ProtoError("ERR_ARG")
        return _len_field(tag, bytes(x["raw"]))
    var = next((v for v in sch.unions[name]["variants"] if v["name"] == x["tag"]), None)
    if var is None:
        raise ProtoError("ERR_ARG")
    return _len_field(var["tag"], encode_struct(sch, var["type"], x["value"], inject))


def encode_message(sch, type_name, v, inject=False):
    m = sch.by_type[type_name]
    out = bytes([sch.wire_version, m["kind"]]) + encode_struct(sch, type_name, v, inject)
    if len(out) > sch.max_message_len:
        raise ProtoError("ERR_LIMIT")
    return out


class _Reader:
    def __init__(self, data):
        self.d = data
        self.pos = 0

    def more(self):
        return self.pos < len(self.d)

    def next(self):
        d = self.d
        if len(d) - self.pos < 2:
            raise ProtoError("ERR_TRUNCATED")
        key = int.from_bytes(d[self.pos:self.pos + 2], "little")
        self.pos += 2
        fid, wt = key >> 3, key & 7
        if fid == 0 or wt > LEN:
            raise ProtoError("ERR_FORMAT")
        if wt == LEN:
            if len(d) - self.pos < 4:
                raise ProtoError("ERR_TRUNCATED")
            n = int.from_bytes(d[self.pos:self.pos + 4], "little")
            self.pos += 4
        else:
            n = WT_WIDTH[wt]
        if len(d) - self.pos < n:
            raise ProtoError("ERR_TRUNCATED")
        val = d[self.pos:self.pos + n]
        self.pos += n
        return fid, wt, val


def decode_struct(sch, name, data):
    fields = {f.id: f for f in sch.structs[name]}
    out = {}
    r = _Reader(data)
    while r.more():
        fid, wt, val = r.next()
        f = fields.get(fid)
        if f is None:
            continue
        if wt != f.wt:
            raise ProtoError("ERR_FORMAT")
        if f.list:
            lst = out.setdefault(f.name, [])
            if len(lst) >= f.max_count:
                raise ProtoError("ERR_LIMIT")
        elif f.name in out:
            raise ProtoError("ERR_DUPLICATE")
        x = _decode_value(sch, f, val)
        if f.list:
            out[f.name].append(x)
        else:
            out[f.name] = x
    for f in sch.structs[name]:
        if f.required and f.name not in out:
            raise ProtoError("ERR_MISSING")
        if f.list:
            out.setdefault(f.name, [])
    return out


def _decode_value(sch, f, val):
    if f.cat == "int":
        x = int.from_bytes(val, "little", signed=f.type == "i32")
        return x
    if f.cat == "enum":
        if not sch.enum_ok(f.type, val[0]):
            raise ProtoError("ERR_FORMAT")
        return val[0]
    if f.cat == "bool":
        if val[0] > 1:
            raise ProtoError("ERR_FORMAT")
        return val[0] == 1
    if f.cat in ("str", "bytes"):
        if len(val) > f.max_len:
            raise ProtoError("ERR_LIMIT")
        if len(val) < f.min_len:
            raise ProtoError("ERR_FORMAT")
        if f.cat == "bytes":
            return bytes(val)
        try:
            return bytes(val).decode("utf-8")
        except UnicodeDecodeError:
            raise ProtoError("ERR_UTF8") from None
    if f.cat == "fixed":
        if len(val) != f.n:
            raise ProtoError("ERR_FORMAT")
        return bytes(val)
    if f.cat == "struct":
        return decode_struct(sch, f.type, val)
    return decode_union(sch, f.type, val)


def decode_union(sch, name, data):
    r = _Reader(data)
    fid, wt, val = r.next()
    if wt != LEN or r.more():
        raise ProtoError("ERR_FORMAT")
    var = next((v for v in sch.unions[name]["variants"] if v["tag"] == fid), None)
    if var is None:
        return {"tag": "Unknown", "unknown_tag": fid, "raw": bytes(val)}
    return {"tag": var["name"], "value": decode_struct(sch, var["type"], val)}


def peek(sch, data):
    if len(data) > sch.max_message_len:
        raise ProtoError("ERR_LIMIT")
    if len(data) < 2:
        raise ProtoError("ERR_TRUNCATED")
    if data[0] != sch.wire_version:
        raise ProtoError("ERR_VERSION")
    if data[1] not in sch.by_kind:
        raise ProtoError("ERR_KIND")
    return sch.by_kind[data[1]]


def decode_message(sch, data):
    m = peek(sch, data)
    return m["type"], decode_struct(sch, m["type"], bytes(data[2:]))


def check_frame(sch, kind, lane, payload_len):
    m = sch.by_kind.get(kind)
    if m is None:
        return "ERR_KIND"
    if lane != sch.lanes[m["lane"]]:
        return "ERR_LANE"
    cap = sch.bulk_max if lane == 3 else sch.max_message_len
    return "ERR_LIMIT" if payload_len > cap else "OK"


# ------------------------------------------------------------------ golden vectors

class _Sampler:
    """Deterministic sample values that exercise every field, both optional states and UTF-8."""

    def __init__(self, sch):
        self.sch = sch
        self.k = 0

    def tick(self):
        self.k += 1
        return self.k

    def struct(self, name, full, variant=None):
        v = {}
        for f in self.sch.structs[name]:
            if f.list:
                v[f.name] = [self.value(f, full, variant) for _ in range(2 if full else 0)]
            elif f.required or full:
                v[f.name] = self.value(f, full, variant)
        return v

    def value(self, f, full, variant):
        k = self.tick()
        if f.cat == "int":
            return {"u8": (k * 37) % 256, "u16": (0x1234 + k * 97) % 65536, "u32": (0x89ABCDEF ^ k) & 0xFFFFFFFF,
                    "u64": 0xFEDCBA9876543210 - k, "i32": -123456 - k}[f.type]
        if f.cat == "enum":
            vals = self.sch.enums[f.type]["values"]
            return vals[k % len(vals)][1]
        if f.cat == "bool":
            return k % 2 == 1
        if f.cat == "str":
            s = f"{f.name} héllo ✓ 🚀 #{k}" if f.max_len >= 64 else f"é{k}"
            return s
        if f.cat == "bytes":
            n = max(f.min_len, 5 + k % 4)
            return bytes((k * 7 + i * 13) % 256 for i in range(n))
        if f.cat == "fixed":
            return bytes((k + i * 11) % 256 for i in range(f.n))
        if f.cat == "struct":
            return self.struct(f.type, full, variant)
        variants = self.sch.unions[f.type]["variants"]
        var = variant or variants[k % len(variants)]["name"]
        if var == "Unknown":
            return {"tag": "Unknown", "unknown_tag": 4000, "raw": bytes([1, 2, 3, 0xFF])}
        vt = next(v["type"] for v in variants if v["name"] == var)
        return {"tag": var, "value": self.struct(vt, full)}


def to_json(sch, name, v, is_union=False):
    """Language-neutral view used to compare decoded values across codecs (camelCase keys,
    u64 as decimal string, bytes as lowercase hex)."""
    if is_union:
        if v["tag"] == "Unknown":
            return {"tag": "Unknown", "unknownTag": v["unknown_tag"], "raw": v["raw"].hex()}
        vt = next(x["type"] for x in sch.unions[name]["variants"] if x["name"] == v["tag"])
        return {"tag": v["tag"], "value": to_json(sch, vt, v["value"])}
    out = {}
    for f in sch.structs[name]:
        if f.name not in v or v[f.name] is None:
            continue
        conv = lambda x, f=f: _json_value(sch, f, x)
        out[camel(f.name)] = [conv(x) for x in v[f.name]] if f.list else conv(v[f.name])
    return out


def _json_value(sch, f, x):
    if f.type == "u64":
        return str(x)
    if f.cat in ("bytes", "fixed"):
        return x.hex()
    if f.cat == "struct":
        return to_json(sch, f.type, x)
    if f.cat == "union":
        return to_json(sch, f.type, x, True)
    return x


def _raw(fid, wt, payload):
    if wt == LEN:
        return _len_field(fid, payload)
    return _key(fid, wt) + payload


def build_vectors(sch):
    smp = _Sampler(sch)
    cases = []
    for m in sch.messages:
        t = m["type"]
        cases.append((f"{t}.min", t, smp.struct(t, False)))
        cases.append((f"{t}.full", t, smp.struct(t, True)))
    block_msgs = [m["type"] for m in sch.messages if any(f.cat == "union" for f in sch.structs[m["type"]])]
    for u in sch.unions.values():
        for var in [v["name"] for v in u["variants"]] + ["Unknown"]:
            for t in block_msgs[:1]:
                cases.append((f"{t}.{var}", t, smp.struct(t, True, var)))
    vectors = []
    for name, t, v in cases:
        canon = encode_message(sch, t, v)
        ext = encode_message(sch, t, v, inject=True)
        dt, dv = decode_message(sch, canon)
        assert dt == t and encode_message(sch, t, dv) == canon, name
        assert decode_message(sch, ext)[1] == dv, name
        vectors.append({"name": name, "type": t, "kind": sch.by_type[t]["kind"], "hex": canon.hex(),
                        "ext_hex": ext.hex(), "json": to_json(sch, t, dv)})

    def msg(t, *fields):
        return bytes([sch.wire_version, sch.by_type[t]["kind"]]) + b"".join(fields)

    u64 = lambda fid, x: _raw(fid, 3, x.to_bytes(8, "little"))
    ping = lambda *extra: msg("Ping", u64(1, 7), u64(2, 9), *extra)
    sid = _raw(1, LEN, bytes(16))
    hello = lambda ver: msg("Hello", _raw(1, 1, b"\x02\x00"), _raw(2, 1, b"\x02\x00"), _raw(3, 0, b"\x01"),
                            _raw(4, LEN, ver), _raw(5, 2, bytes(4)))
    commit = lambda block: msg("RenderBlockCommit", sid, u64(2, 1), u64(3, 2), u64(4, 3), _raw(5, LEN, block))
    md = lambda payload: _raw(1, LEN, payload)
    neg = [
        ("empty", b"", "ERR_TRUNCATED"),
        ("one_byte", bytes([sch.wire_version]), "ERR_TRUNCATED"),
        ("bad_version", bytes([1]) + ping()[1:], "ERR_VERSION"),
        ("unknown_kind", bytes([sch.wire_version, 0x3F]), "ERR_KIND"),
        ("key_truncated", ping(b"\x08"), "ERR_TRUNCATED"),
        ("field_id_zero", ping(_raw(0, 0, b"\x00")), "ERR_FORMAT"),
        ("wire_type_5", ping(_key(9, 5)), "ERR_FORMAT"),
        ("fixed_value_truncated", msg("Ping", u64(1, 7), _key(2, 3) + b"\x01\x02\x03"), "ERR_TRUNCATED"),
        ("len_prefix_truncated", msg("Ping", u64(1, 7), u64(2, 9), _key(9, LEN) + b"\x01\x00"), "ERR_TRUNCATED"),
        ("len_past_end", msg("Ping", u64(1, 7), u64(2, 9), _key(9, LEN) + b"\xff\xff\xff\xff\x00"), "ERR_TRUNCATED"),
        ("wire_type_mismatch", msg("Ping", _raw(1, 2, bytes(4)), u64(2, 9)), "ERR_FORMAT"),
        ("duplicate_scalar", ping(u64(1, 8)), "ERR_DUPLICATE"),
        ("missing_required", msg("Ping", u64(1, 7)), "ERR_MISSING"),
        ("str_too_long", hello(b"a" * 65), "ERR_LIMIT"),
        ("utf8_invalid", hello(b"\xc3\x28"), "ERR_UTF8"),
        ("utf8_overlong", hello(b"\xc0\xaf"), "ERR_UTF8"),
        ("utf8_surrogate", hello(b"\xed\xa0\x80"), "ERR_UTF8"),
        ("utf8_above_max", hello(b"\xf4\x90\x80\x80"), "ERR_UTF8"),
        ("bool_two", msg("SubscribeSession", sid, _raw(2, 0, b"\x02")), "ERR_FORMAT"),
        ("fixed_wrong_len", msg("FocusSession", _raw(1, LEN, bytes(15))), "ERR_FORMAT"),
        ("closed_enum_unknown", msg("GrantCredit", _raw(1, 0, b"\x04"), _raw(2, 2, bytes(4)), _raw(3, 2, bytes(4))),
         "ERR_FORMAT"),
        ("list_over_max", msg("SendPrompt", _raw(1, LEN, bytes(16)), _raw(2, LEN, bytes(16)), _raw(3, LEN, b"hi"),
                              *[_raw(4, LEN, bytes(32))] * 17), "ERR_LIMIT"),
        ("bytes_under_min", msg("ApproveAction", _raw(1, LEN, bytes(16)), _raw(2, LEN, bytes(16)),
                                _raw(3, LEN, bytes(16)), _raw(4, 0, b"\x01"), _raw(5, LEN, bytes(15))), "ERR_FORMAT"),
        ("union_empty", commit(b""), "ERR_TRUNCATED"),
        ("union_not_len", commit(_raw(1, 0, b"\x00")), "ERR_FORMAT"),
        ("union_trailing", commit(md(md(b"x")) + b"\x00"), "ERR_FORMAT"),
        ("nested_missing", commit(md(b"")), "ERR_MISSING"),
        ("nested_utf8", commit(md(md(b"\xff"))), "ERR_UTF8"),
    ]
    negatives = []
    for name, data, status in neg:
        try:
            decode_message(sch, data)
            got = "OK"
        except ProtoError as e:
            got = e.status
        assert got == status, (name, got, status)
        negatives.append({"name": name, "hex": data.hex(), "status": status})
    frames = []
    for m in sch.messages:
        lane = sch.lanes[m["lane"]]
        cap = sch.bulk_max if lane == 3 else sch.max_message_len
        for ln, plen in ((lane, cap), ((lane + 1) % 4, 16), (4, 16), (lane, cap + 1)):
            frames.append({"kind": m["kind"], "lane": ln, "len": plen, "status": check_frame(sch, m["kind"], ln, plen)})
    frames.append({"kind": 0x3F, "lane": 0, "len": 16, "status": "ERR_KIND"})
    return {"wire_version": sch.wire_version, "max_message_len": sch.max_message_len, "vectors": vectors,
            "negatives": negatives, "frames": frames}


# ------------------------------------------------------------------ C11

def c_struct(n):
    return "BorgProto" + n


def c_fn(n):
    return snake(n)


def c_enum_const(enum, val):
    return f"BORG_PROTO_{snake(enum).upper()}_{val}"


def c_kind(t):
    return f"BORG_PROTO_KIND_{snake(t).upper()}"


def c_tag(union, var):
    return f"BORG_PROTO_{snake(union).upper()}_{snake(var).upper()}"


C_SCALAR = {"u8": "uint8_t", "bool": "uint8_t", "u16": "uint16_t", "u32": "uint32_t", "i32": "int32_t",
            "u64": "uint64_t"}


def c_member(f):
    if f.cat in ("int", "bool"):
        t, suffix = C_SCALAR[f.type], ""
    elif f.cat == "enum":
        t, suffix = "uint8_t", ""
    elif f.cat in ("str", "bytes"):
        t, suffix = "borg_proto_slice", ""
    elif f.cat == "fixed":
        t, suffix = "uint8_t", f"[{f.n}]"
    else:
        t, suffix = c_struct(f.type), ""
    lines = []
    if f.optional:
        lines.append(f"    uint8_t has_{f.name};")
    if f.list:
        lines.append(f"    {t} {f.name}[{f.max_count}]{suffix};")
        lines.append(f"    uint32_t {f.name}_count;")
    else:
        lines.append(f"    {t} {f.name}{suffix};")
    return lines


def c_header(sch):
    o = []
    w = o.append
    w("/* Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit. */")
    w("#ifndef BORG_PROTO_H")
    w("#define BORG_PROTO_H")
    w("")
    w("#include <stddef.h>")
    w("#include <stdint.h>")
    w("")
    w("#ifdef __cplusplus")
    w('extern "C" {')
    w("#endif")
    w("")
    w("/* Borg Protocol v2 payload codec: C11, no allocation, no global state. Decoded str/bytes")
    w(" * slices borrow from the input buffer, which must outlive the decoded struct. Encoders follow")
    w(" * the borg_crypto.h buffer convention: with out == NULL and out_cap == 0 they store the needed")
    w(" * size in *out_len and return BORG_PROTO_ERR_BUFFER. */")
    w(f"#define BORG_PROTO_WIRE_VERSION {sch.wire_version}u")
    w(f"#define BORG_PROTO_MAX_MESSAGE_LEN {sch.max_message_len}u")
    w(f"#define BORG_PROTO_BULK_MAX_MESSAGE_LEN {sch.bulk_max}u")
    w(f"#define BORG_PROTO_MAX_DEPTH {sch.max_depth}u")
    w("")
    w("typedef enum borg_proto_status {")
    for n, v in sch.status:
        w(f"    BORG_PROTO_{n} = {v},")
    w("} borg_proto_status;")
    w("")
    w("typedef struct borg_proto_slice {")
    w("    const uint8_t *ptr;")
    w("    uint32_t len;")
    w("} borg_proto_slice;")
    w("")
    for name, e in sch.enums.items():
        w(f"/* {name}: {'closed' if e.get('closed') else 'open (decoders keep unknown values)'}. */")
        w("enum {")
        for vn, vv in e["values"]:
            w(f"    {c_enum_const(name, vn)} = {vv},")
        w("};")
    w("")
    w("enum {")
    for m in sch.messages:
        w(f"    {c_kind(m['type'])} = 0x{m['kind']:02X}, /* {m['wire_name']}: {m['direction']}, {m['lane']} */")
    w("};")
    w("")
    for n in sch.ordered_types():
        if n in sch.unions:
            u = sch.unions[n]
            w("enum {")
            for v in u["variants"]:
                w(f"    {c_tag(n, v['name'])} = {v['tag']},")
            w("};")
            w(f"/* tag selects the member of v; any other tag is an unknown variant kept verbatim in unknown. */")
            w(f"typedef struct {c_struct(n)} {{")
            w("    uint16_t tag;")
            w("    borg_proto_slice unknown;")
            w("    union {")
            for v in u["variants"]:
                w(f"        {c_struct(v['type'])} {c_fn(v['name'])};")
            w("    } v;")
            w(f"}} {c_struct(n)};")
        else:
            w(f"typedef struct {c_struct(n)} {{")
            for f in sch.structs[n]:
                o.extend(c_member(f))
            w(f"}} {c_struct(n)};")
        w("")
    w("typedef struct BorgProtoMessage {")
    w("    uint8_t kind;")
    w("    union {")
    for m in sch.messages:
        w(f"        {c_struct(m['type'])} {c_fn(m['type'])};")
    w("    } u;")
    w("} BorgProtoMessage;")
    w("")
    w("const char *borg_proto_status_str(borg_proto_status st);")
    w("/* Mandatory lane (0..3) of a MsgKind, or BORG_PROTO_ERR_KIND. */")
    w("int borg_proto_kind_lane(uint8_t kind);")
    w("/* 1 for client -> daemon commands, 0 for daemon -> client events, BORG_PROTO_ERR_KIND otherwise. */")
    w("int borg_proto_kind_is_command(uint8_t kind);")
    w("/* Frame invariant: known kind (ERR_KIND), its mandatory lane (ERR_LANE) and the lane's payload cap")
    w(" * (ERR_LIMIT; 4096 on L3_BULK). Call after borg_aead_open with the header fields. */")
    w("borg_proto_status borg_proto_check_frame(uint8_t kind, uint8_t lane, size_t payload_len);")
    w("/* Validates length, wire version and kind of a payload and returns its kind. */")
    w("borg_proto_status borg_proto_peek(const uint8_t *in, size_t in_len, uint8_t *kind);")
    w("borg_proto_status borg_proto_decode(const uint8_t *in, size_t in_len, BorgProtoMessage *out);")
    w("borg_proto_status borg_proto_encode(const BorgProtoMessage *msg, uint8_t *out, size_t out_cap, size_t *out_len);")
    for m in sch.messages:
        t, fn = c_struct(m["type"]), c_fn(m["type"])
        w(f"borg_proto_status borg_proto_encode_{fn}(const {t} *msg, uint8_t *out, size_t out_cap, size_t *out_len);")
        w(f"borg_proto_status borg_proto_decode_{fn}(const uint8_t *in, size_t in_len, {t} *out);")
    w("")
    w("#ifdef __cplusplus")
    w("}")
    w("#endif")
    w("")
    w("#endif /* BORG_PROTO_H */")
    return "\n".join(o) + "\n"


C_RUNTIME = r"""
typedef struct bp_w {
    uint8_t *buf;
    size_t cap;
    size_t len;
} bp_w;

typedef struct bp_r {
    const uint8_t *p;
    size_t len;
    size_t pos;
} bp_r;

typedef struct bp_f {
    uint32_t id;
    uint32_t wt;
    const uint8_t *p;
    size_t len;
} bp_f;

#define BP_TRY(expr)                                                                                        \
    do {                                                                                                    \
        borg_proto_status bp_st_ = (expr);                                                                  \
        if (bp_st_ != BORG_PROTO_OK) return bp_st_;                                                         \
    } while (0)

/* Writes only what fits; len always counts the full encoding so callers learn the needed size. */
static void bp_put(bp_w *w, const uint8_t *src, size_t n) {
    if (n && w->buf && w->len <= w->cap && n <= w->cap - w->len) memcpy(w->buf + w->len, src, n);
    w->len += n;
}

static void bp_le(uint8_t *dst, uint64_t v, size_t n) {
    for (size_t i = 0; i < n; i++) dst[i] = (uint8_t)(v >> (8 * i));
}

static uint64_t bp_get(const uint8_t *src, size_t n) {
    uint64_t v = 0;
    for (size_t i = 0; i < n; i++) v |= (uint64_t)src[i] << (8 * i);
    return v;
}

static void bp_key(bp_w *w, uint32_t id, uint32_t wt) {
    uint8_t b[2];
    bp_le(b, (id << 3) | wt, 2);
    bp_put(w, b, 2);
}

static void bp_fixed(bp_w *w, uint32_t id, uint32_t wt, uint64_t v) {
    static const size_t width[4] = {1, 2, 4, 8};
    uint8_t b[8];
    bp_key(w, id, wt);
    bp_le(b, v, width[wt]);
    bp_put(w, b, width[wt]);
}

static size_t bp_begin(bp_w *w, uint32_t id) {
    static const uint8_t zero[4] = {0, 0, 0, 0};
    bp_key(w, id, 4);
    size_t at = w->len;
    bp_put(w, zero, 4);
    return at;
}

static void bp_end(bp_w *w, size_t at) {
    if (w->buf && at <= w->cap && w->cap - at >= 4) bp_le(w->buf + at, w->len - at - 4, 4);
}

static int bp_utf8(const uint8_t *s, size_t n) {
    size_t i = 0;
    while (i < n) {
        uint8_t c = s[i];
        size_t k;
        uint32_t cp;
        if (c < 0x80) {
            i++;
            continue;
        } else if (c >= 0xC2 && c <= 0xDF) {
            k = 1;
            cp = c & 0x1Fu;
        } else if (c >= 0xE0 && c <= 0xEF) {
            k = 2;
            cp = c & 0x0Fu;
        } else if (c >= 0xF0 && c <= 0xF4) {
            k = 3;
            cp = c & 0x07u;
        } else {
            return 0;
        }
        if (n - i - 1 < k) return 0;
        for (size_t j = 1; j <= k; j++) {
            if ((s[i + j] & 0xC0) != 0x80) return 0;
            cp = (cp << 6) | (s[i + j] & 0x3Fu);
        }
        if ((k == 2 && cp < 0x800) || (k == 3 && cp < 0x10000) || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF))
            return 0;
        i += k + 1;
    }
    return 1;
}

static borg_proto_status bp_slice(bp_w *w, uint32_t id, borg_proto_slice s, uint32_t min, uint32_t max, int text) {
    if (s.len && !s.ptr) return BORG_PROTO_ERR_ARG;
    if (s.len > max) return BORG_PROTO_ERR_LIMIT;
    if (s.len < min) return BORG_PROTO_ERR_FORMAT;
    if (text && !bp_utf8(s.ptr, s.len)) return BORG_PROTO_ERR_UTF8;
    uint8_t b[4];
    bp_key(w, id, 4);
    bp_le(b, s.len, 4);
    bp_put(w, b, 4);
    bp_put(w, s.ptr, s.len);
    return BORG_PROTO_OK;
}

static void bp_array(bp_w *w, uint32_t id, const uint8_t *p, size_t n) {
    uint8_t b[4];
    bp_key(w, id, 4);
    bp_le(b, n, 4);
    bp_put(w, b, 4);
    bp_put(w, p, n);
}

static borg_proto_status bp_next(bp_r *r, bp_f *f) {
    static const size_t width[4] = {1, 2, 4, 8};
    size_t n;
    if (r->len - r->pos < 2) return BORG_PROTO_ERR_TRUNCATED;
    uint32_t key = (uint32_t)bp_get(r->p + r->pos, 2);
    r->pos += 2;
    f->id = key >> 3;
    f->wt = key & 7u;
    if (f->id == 0 || f->wt > 4) return BORG_PROTO_ERR_FORMAT;
    if (f->wt == 4) {
        if (r->len - r->pos < 4) return BORG_PROTO_ERR_TRUNCATED;
        n = (size_t)bp_get(r->p + r->pos, 4);
        r->pos += 4;
    } else {
        n = width[f->wt];
    }
    if (r->len - r->pos < n) return BORG_PROTO_ERR_TRUNCATED;
    f->p = r->p + r->pos;
    f->len = n;
    r->pos += n;
    return BORG_PROTO_OK;
}

static borg_proto_status bp_take_slice(const bp_f *f, borg_proto_slice *out, uint32_t min, uint32_t max, int text) {
    if (f->len > max) return BORG_PROTO_ERR_LIMIT;
    if (f->len < min) return BORG_PROTO_ERR_FORMAT;
    if (text && !bp_utf8(f->p, f->len)) return BORG_PROTO_ERR_UTF8;
    out->ptr = f->p;
    out->len = (uint32_t)f->len;
    return BORG_PROTO_OK;
}

static borg_proto_status bp_take_bool(const bp_f *f, uint8_t *out) {
    if (f->p[0] > 1) return BORG_PROTO_ERR_FORMAT;
    *out = f->p[0];
    return BORG_PROTO_OK;
}

static borg_proto_status bp_take_array(const bp_f *f, uint8_t *out, size_t n) {
    if (f->len != n) return BORG_PROTO_ERR_FORMAT;
    memcpy(out, f->p, n);
    return BORG_PROTO_OK;
}

static borg_proto_status bp_preamble(const uint8_t *in, size_t in_len) {
    if (in_len > BORG_PROTO_MAX_MESSAGE_LEN) return BORG_PROTO_ERR_LIMIT;
    if (in_len < 2) return BORG_PROTO_ERR_TRUNCATED;
    if (in[0] != BORG_PROTO_WIRE_VERSION) return BORG_PROTO_ERR_VERSION;
    return BORG_PROTO_OK;
}
"""


def c_enum_valid(sch, f, expr):
    vals = [v for _, v in sch.enums[f.type]["values"]]
    return " && ".join(f"{expr} != {v}" for v in vals)


def c_enc_value(sch, f, expr, o, ind):
    w = lambda s: o.append(ind + s)
    if f.cat == "int":
        cast = f"(uint64_t)(uint32_t){expr}" if f.type == "i32" else expr
        w(f"bp_fixed(w, {f.id}, {f.wt}, {cast});")
    elif f.cat == "bool":
        w(f"if ({expr} > 1) return BORG_PROTO_ERR_FORMAT;")
        w(f"bp_fixed(w, {f.id}, 0, {expr});")
    elif f.cat == "enum":
        if sch.closed(f.type):
            w(f"if ({c_enum_valid(sch, f, expr)}) return BORG_PROTO_ERR_FORMAT;")
        w(f"bp_fixed(w, {f.id}, 0, {expr});")
    elif f.cat in ("str", "bytes"):
        w(f"BP_TRY(bp_slice(w, {f.id}, {expr}, {f.min_len}, {f.max_len}, {int(f.cat == 'str')}));")
    elif f.cat == "fixed":
        w(f"bp_array(w, {f.id}, {expr}, {f.n});")
    else:
        w("{")
        w(f"    size_t at = bp_begin(w, {f.id});")
        w(f"    BP_TRY(enc_{c_fn(f.type)}(w, &{expr}));")
        w("    bp_end(w, at);")
        w("}")


def c_dec_value(sch, f, expr, o, ind):
    w = lambda s: o.append(ind + s)
    if f.cat == "int":
        width = WT_WIDTH[f.wt]
        if f.type == "i32":
            w(f"{expr} = (int32_t)(uint32_t)bp_get(fl.p, 4);")
        else:
            w(f"{expr} = ({C_SCALAR[f.type]})bp_get(fl.p, {width});")
    elif f.cat == "bool":
        w(f"BP_TRY(bp_take_bool(&fl, &{expr}));")
    elif f.cat == "enum":
        if sch.closed(f.type):
            w(f"if ({c_enum_valid(sch, f, 'fl.p[0]')}) return BORG_PROTO_ERR_FORMAT;")
        w(f"{expr} = fl.p[0];")
    elif f.cat in ("str", "bytes"):
        w(f"BP_TRY(bp_take_slice(&fl, &{expr}, {f.min_len}, {f.max_len}, {int(f.cat == 'str')}));")
    elif f.cat == "fixed":
        w(f"BP_TRY(bp_take_array(&fl, {expr}, {f.n}));")
    else:
        w(f"BP_TRY(dec_{c_fn(f.type)}(fl.p, fl.len, &{expr}));")


def c_source(sch):
    o = []
    w = o.append
    w("/* Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit. */")
    w('#include "borg_proto.h"')
    w("")
    w("#include <string.h>")
    o.extend(C_RUNTIME.rstrip("\n").split("\n"))
    w("")
    order = sch.ordered_types()
    for n in order:
        w(f"static borg_proto_status enc_{c_fn(n)}(bp_w *w, const {c_struct(n)} *v);")
        w(f"static borg_proto_status dec_{c_fn(n)}(const uint8_t *p, size_t n, {c_struct(n)} *v);")
    for n in order:
        w("")
        if n in sch.unions:
            vs = sch.unions[n]["variants"]
            w(f"static borg_proto_status enc_{c_fn(n)}(bp_w *w, const {c_struct(n)} *v) {{")
            w("    size_t at;")
            w("    switch (v->tag) {")
            for var in vs:
                w(f"    case {c_tag(n, var['name'])}:")
                w(f"        at = bp_begin(w, {var['tag']});")
                w(f"        BP_TRY(enc_{c_fn(var['type'])}(w, &v->v.{c_fn(var['name'])}));")
                w("        bp_end(w, at);")
                w("        return BORG_PROTO_OK;")
            w("    default:")
            w(f"        if (v->tag == 0 || v->tag > {MAX_FIELD_ID} || (v->unknown.len && !v->unknown.ptr)) return BORG_PROTO_ERR_ARG;")
            w("        if (v->unknown.len > BORG_PROTO_MAX_MESSAGE_LEN) return BORG_PROTO_ERR_LIMIT;")
            w("        bp_array(w, v->tag, v->unknown.ptr, v->unknown.len);")
            w("        return BORG_PROTO_OK;")
            w("    }")
            w("}")
            w("")
            w(f"static borg_proto_status dec_{c_fn(n)}(const uint8_t *p, size_t n, {c_struct(n)} *v) {{")
            w("    bp_r r = {p, n, 0};")
            w("    bp_f fl;")
            w("    BP_TRY(bp_next(&r, &fl));")
            w("    if (fl.wt != 4 || r.pos != r.len) return BORG_PROTO_ERR_FORMAT;")
            w("    v->tag = (uint16_t)fl.id;")
            w("    switch (fl.id) {")
            for var in vs:
                w(f"    case {c_tag(n, var['name'])}:")
                w(f"        return dec_{c_fn(var['type'])}(fl.p, fl.len, &v->v.{c_fn(var['name'])});")
            w("    default:")
            w("        v->unknown.ptr = fl.p;")
            w("        v->unknown.len = (uint32_t)fl.len;")
            w("        return BORG_PROTO_OK;")
            w("    }")
            w("}")
            continue
        fields = sch.structs[n]
        w(f"static borg_proto_status enc_{c_fn(n)}(bp_w *w, const {c_struct(n)} *v) {{")
        if not fields:
            w("    (void)w;")
            w("    (void)v;")
        for f in fields:
            if f.list:
                w(f"    if (v->{f.name}_count > {f.max_count}) return BORG_PROTO_ERR_LIMIT;")
                w(f"    for (uint32_t i = 0; i < v->{f.name}_count; i++) {{")
                c_enc_value(sch, f, f"v->{f.name}[i]", o, "        ")
                w("    }")
            elif f.optional:
                w(f"    if (v->has_{f.name}) {{")
                c_enc_value(sch, f, f"v->{f.name}", o, "        ")
                w("    }")
            else:
                c_enc_value(sch, f, f"v->{f.name}", o, "    ")
        w("    return BORG_PROTO_OK;")
        w("}")
        w("")
        req = sum(1 << f.id for f in fields if f.required)
        w(f"static borg_proto_status dec_{c_fn(n)}(const uint8_t *p, size_t n, {c_struct(n)} *v) {{")
        w("    bp_r r = {p, n, 0};")
        w("    uint64_t seen = 0;")
        w("    while (r.pos < r.len) {")
        w("        bp_f fl;")
        w("        BP_TRY(bp_next(&r, &fl));")
        w("        switch (fl.id) {")
        for f in fields:
            w(f"        case {f.id}:")
            w(f"            if (fl.wt != {f.wt}) return BORG_PROTO_ERR_FORMAT;")
            if f.list:
                w(f"            if (v->{f.name}_count >= {f.max_count}) return BORG_PROTO_ERR_LIMIT;")
                c_dec_value(sch, f, f"v->{f.name}[v->{f.name}_count]", o, "            ")
                w(f"            v->{f.name}_count++;")
            else:
                w(f"            if (seen & (UINT64_C(1) << {f.id})) return BORG_PROTO_ERR_DUPLICATE;")
                w(f"            seen |= UINT64_C(1) << {f.id};")
                c_dec_value(sch, f, f"v->{f.name}", o, "            ")
                if f.optional:
                    w(f"            v->has_{f.name} = 1;")
            w("            break;")
        w("        default:")
        w("            break;")
        w("        }")
        w("    }")
        w(f"    if ((seen & UINT64_C(0x{req:X})) != UINT64_C(0x{req:X})) return BORG_PROTO_ERR_MISSING;")
        w("    return BORG_PROTO_OK;")
        w("}")
    w("")
    w("const char *borg_proto_status_str(borg_proto_status st) {")
    w("    switch (st) {")
    for nm, _ in sch.status:
        w(f'    case BORG_PROTO_{nm}: return "{nm}";')
    w("    }")
    w('    return "unknown status";')
    w("}")
    w("")
    w("int borg_proto_kind_lane(uint8_t kind) {")
    w("    switch (kind) {")
    for m in sch.messages:
        w(f"    case {c_kind(m['type'])}: return {sch.lanes[m['lane']]};")
    w("    default: return BORG_PROTO_ERR_KIND;")
    w("    }")
    w("}")
    w("")
    w("int borg_proto_kind_is_command(uint8_t kind) {")
    w("    if (borg_proto_kind_lane(kind) < 0) return BORG_PROTO_ERR_KIND;")
    cmds = [m["kind"] for m in sch.messages if m["direction"] == "client_to_daemon"]
    assert cmds == list(range(min(cmds), max(cmds) + 1))
    w(f"    return kind >= 0x{min(cmds):02X} && kind <= 0x{max(cmds):02X};")
    w("}")
    w("")
    w("borg_proto_status borg_proto_check_frame(uint8_t kind, uint8_t lane, size_t payload_len) {")
    w("    int want = borg_proto_kind_lane(kind);")
    w("    if (want < 0) return BORG_PROTO_ERR_KIND;")
    w("    if (lane != want) return BORG_PROTO_ERR_LANE;")
    w("    if (payload_len > (lane == 3 ? BORG_PROTO_BULK_MAX_MESSAGE_LEN : BORG_PROTO_MAX_MESSAGE_LEN)) return BORG_PROTO_ERR_LIMIT;")
    w("    return BORG_PROTO_OK;")
    w("}")
    w("")
    w("borg_proto_status borg_proto_peek(const uint8_t *in, size_t in_len, uint8_t *kind) {")
    w("    if (!kind || (!in && in_len)) return BORG_PROTO_ERR_ARG;")
    w("    BP_TRY(bp_preamble(in, in_len));")
    w("    if (borg_proto_kind_lane(in[1]) < 0) return BORG_PROTO_ERR_KIND;")
    w("    *kind = in[1];")
    w("    return BORG_PROTO_OK;")
    w("}")
    w("")
    w("static borg_proto_status bp_finish(bp_w *w, borg_proto_status st, size_t *out_len) {")
    w("    if (st != BORG_PROTO_OK) return st;")
    w("    if (w->len > BORG_PROTO_MAX_MESSAGE_LEN) return BORG_PROTO_ERR_LIMIT;")
    w("    *out_len = w->len;")
    w("    return w->len > w->cap ? BORG_PROTO_ERR_BUFFER : BORG_PROTO_OK;")
    w("}")
    for m in sch.messages:
        t, fn = c_struct(m["type"]), c_fn(m["type"])
        w("")
        w(f"borg_proto_status borg_proto_encode_{fn}(const {t} *msg, uint8_t *out, size_t out_cap, size_t *out_len) {{")
        w("    if (!msg || !out_len || (!out && out_cap)) return BORG_PROTO_ERR_ARG;")
        w("    bp_w w = {out, out_cap, 0};")
        w(f"    const uint8_t pre[2] = {{BORG_PROTO_WIRE_VERSION, {c_kind(m['type'])}}};")
        w("    bp_put(&w, pre, 2);")
        w(f"    return bp_finish(&w, enc_{fn}(&w, msg), out_len);")
        w("}")
        w("")
        w(f"borg_proto_status borg_proto_decode_{fn}(const uint8_t *in, size_t in_len, {t} *out) {{")
        w("    if (!out || (!in && in_len)) return BORG_PROTO_ERR_ARG;")
        w("    memset(out, 0, sizeof *out);")
        w("    borg_proto_status st = bp_preamble(in, in_len);")
        w(f"    if (st == BORG_PROTO_OK && in[1] != {c_kind(m['type'])}) st = BORG_PROTO_ERR_KIND;")
        w(f"    if (st == BORG_PROTO_OK) st = dec_{fn}(in + 2, in_len - 2, out);")
        w("    if (st != BORG_PROTO_OK) memset(out, 0, sizeof *out);")
        w("    return st;")
        w("}")
    w("")
    w("borg_proto_status borg_proto_decode(const uint8_t *in, size_t in_len, BorgProtoMessage *out) {")
    w("    uint8_t kind;")
    w("    if (!out) return BORG_PROTO_ERR_ARG;")
    w("    memset(out, 0, sizeof *out);")
    w("    BP_TRY(borg_proto_peek(in, in_len, &kind));")
    w("    out->kind = kind;")
    w("    switch (kind) {")
    for m in sch.messages:
        fn = c_fn(m["type"])
        w(f"    case {c_kind(m['type'])}: return borg_proto_decode_{fn}(in, in_len, &out->u.{fn});")
    w("    default: return BORG_PROTO_ERR_KIND;")
    w("    }")
    w("}")
    w("")
    w("borg_proto_status borg_proto_encode(const BorgProtoMessage *msg, uint8_t *out, size_t out_cap, size_t *out_len) {")
    w("    if (!msg) return BORG_PROTO_ERR_ARG;")
    w("    switch (msg->kind) {")
    for m in sch.messages:
        fn = c_fn(m["type"])
        w(f"    case {c_kind(m['type'])}: return borg_proto_encode_{fn}(&msg->u.{fn}, out, out_cap, out_len);")
    w("    default: return BORG_PROTO_ERR_KIND;")
    w("    }")
    w("}")
    return "\n".join(o) + "\n"


def _c_bytes(name, data):
    out = [f"static const uint8_t {name}[] = {{"]
    for i in range(0, max(len(data), 1), 20):
        chunk = data[i:i + 20] or b"\x00"
        out.append("    " + ", ".join(f"0x{b:02x}" for b in chunk) + ",")
    out.append("};")
    return out


def c_test(sch, vec):
    o = []
    w = o.append
    w("/* Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit. */")
    w('#include "borg_proto.h"')
    w("")
    w("#include <stdio.h>")
    w("#include <stdlib.h>")
    w("#include <string.h>")
    w("")
    w("typedef struct vec {")
    w("    const char *name;")
    w("    uint8_t kind;")
    w("    const uint8_t *data;")
    w("    size_t len;")
    w("    const uint8_t *ext;")
    w("    size_t ext_len;")
    w("} vec;")
    w("")
    w("typedef struct neg {")
    w("    const char *name;")
    w("    const uint8_t *data;")
    w("    size_t len;")
    w("    borg_proto_status status;")
    w("} neg;")
    w("")
    for i, v in enumerate(vec["vectors"]):
        o.extend(_c_bytes(f"v{i}", bytes.fromhex(v["hex"])))
        o.extend(_c_bytes(f"x{i}", bytes.fromhex(v["ext_hex"])))
    for i, v in enumerate(vec["negatives"]):
        o.extend(_c_bytes(f"n{i}", bytes.fromhex(v["hex"])))
    w("")
    w("static const vec VECTORS[] = {")
    for i, v in enumerate(vec["vectors"]):
        w(f'    {{"{v["name"]}", 0x{v["kind"]:02X}, v{i}, {len(v["hex"]) // 2}, x{i}, {len(v["ext_hex"]) // 2}}},')
    w("};")
    w("")
    w("static const neg NEGATIVES[] = {")
    for i, v in enumerate(vec["negatives"]):
        w(f'    {{"{v["name"]}", n{i}, {len(v["hex"]) // 2}, BORG_PROTO_{v["status"]}}},')
    w("};")
    w("")
    w("static const struct { uint8_t kind, lane; size_t len; borg_proto_status status; } FRAMES[] = {")
    for f in vec["frames"]:
        w(f'    {{0x{f["kind"]:02X}, {f["lane"]}, {f["len"]}, BORG_PROTO_{f["status"]}}},')
    w("};")
    w(C_TEST_BODY)
    return "\n".join(o) + "\n"


C_TEST_BODY = r"""
#define COUNT(a) (sizeof(a) / sizeof((a)[0]))

static int failures;
static size_t checks;

#define CHECK(cond, ...)                                                                                    \
    do {                                                                                                    \
        checks++;                                                                                           \
        if (!(cond)) {                                                                                      \
            failures++;                                                                                     \
            fprintf(stderr, "FAIL %s:%d: ", __FILE__, __LINE__);                                            \
            fprintf(stderr, __VA_ARGS__);                                                                   \
            fputc('\n', stderr);                                                                            \
        }                                                                                                   \
    } while (0)

/* Exact-size heap copy so ASan flags any read past the end of a payload. */
static uint8_t *dup_exact(const uint8_t *p, size_t n) {
    uint8_t *b = malloc(n ? n : 1);
    if (!b) abort();
    if (n) memcpy(b, p, n);
    return b;
}

static BorgProtoMessage *new_msg(void) {
    BorgProtoMessage *m = calloc(1, sizeof *m);
    if (!m) abort();
    return m;
}

/* Decodes data and re-encodes it; returns the decode status, fills out/out_len on success. */
static borg_proto_status reencode(const uint8_t *data, size_t len, uint8_t *out, size_t cap, size_t *out_len,
                                  borg_proto_status *enc_st) {
    BorgProtoMessage *m = new_msg();
    uint8_t *copy = dup_exact(data, len);
    borg_proto_status st = borg_proto_decode(copy, len, m);
    *enc_st = st == BORG_PROTO_OK ? borg_proto_encode(m, out, cap, out_len) : st;
    free(copy);
    free(m);
    return st;
}

static void test_vectors(void) {
    static uint8_t out[BORG_PROTO_MAX_MESSAGE_LEN];
    for (size_t i = 0; i < COUNT(VECTORS); i++) {
        const vec *v = &VECTORS[i];
        size_t n = 0;
        borg_proto_status enc;
        borg_proto_status st = reencode(v->data, v->len, out, sizeof out, &n, &enc);
        CHECK(st == BORG_PROTO_OK && enc == BORG_PROTO_OK, "%s: decode %s encode %s", v->name,
              borg_proto_status_str(st), borg_proto_status_str(enc));
        CHECK(n == v->len && memcmp(out, v->data, n) == 0, "%s: re-encoding differs from golden bytes", v->name);

        BorgProtoMessage *m = new_msg();
        CHECK(borg_proto_decode(v->data, v->len, m) == BORG_PROTO_OK && m->kind == v->kind, "%s: kind", v->name);
        size_t need = 0;
        CHECK(borg_proto_encode(m, NULL, 0, &need) == BORG_PROTO_ERR_BUFFER && need == v->len, "%s: size query",
              v->name);
        CHECK(borg_proto_encode(m, out, v->len - 1, &need) == BORG_PROTO_ERR_BUFFER, "%s: short buffer", v->name);
        CHECK(borg_proto_check_frame(m->kind, (uint8_t)borg_proto_kind_lane(m->kind), v->len) == BORG_PROTO_OK,
              "%s: golden payload violates its lane", v->name);
        free(m);

        /* Forward compatibility: unknown fields of every wire type, in every struct, are skipped. */
        st = reencode(v->ext, v->ext_len, out, sizeof out, &n, &enc);
        CHECK(st == BORG_PROTO_OK && enc == BORG_PROTO_OK && n == v->len && memcmp(out, v->data, n) == 0,
              "%s: unknown fields not skipped (%s)", v->name, borg_proto_status_str(st));

        /* Every truncation fails cleanly or is itself a valid canonical message. */
        for (size_t k = 0; k < v->len; k++) {
            st = reencode(v->data, k, out, sizeof out, &n, &enc);
            if (st == BORG_PROTO_OK) CHECK(enc == BORG_PROTO_OK && n == k && memcmp(out, v->data, k) == 0,
                                           "%s: prefix %zu accepted inconsistently", v->name, k);
        }
        /* Corruption never crashes, and anything accepted re-encodes. */
        static const uint8_t masks[] = {0x01, 0x80, 0xFF};
        uint8_t *bad = dup_exact(v->data, v->len);
        for (size_t k = 0; k < v->len; k++) {
            for (size_t j = 0; j < COUNT(masks); j++) {
                bad[k] ^= masks[j];
                st = reencode(bad, v->len, out, sizeof out, &n, &enc);
                if (st == BORG_PROTO_OK) CHECK(enc == BORG_PROTO_OK, "%s: corrupt byte %zu re-encode %s", v->name, k,
                                               borg_proto_status_str(enc));
                bad[k] ^= masks[j];
            }
        }
        free(bad);
    }
}

static void test_negatives(void) {
    BorgProtoMessage *m = new_msg();
    for (size_t i = 0; i < COUNT(NEGATIVES); i++) {
        const neg *v = &NEGATIVES[i];
        uint8_t *copy = dup_exact(v->data, v->len);
        borg_proto_status st = borg_proto_decode(copy, v->len, m);
        CHECK(st == v->status, "%s: got %s want %s", v->name, borg_proto_status_str(st),
              borg_proto_status_str(v->status));
        free(copy);
    }
    uint8_t *big = calloc(1, BORG_PROTO_MAX_MESSAGE_LEN + 1);
    if (!big) abort();
    big[0] = BORG_PROTO_WIRE_VERSION;
    big[1] = BORG_PROTO_KIND_PING;
    CHECK(borg_proto_decode(big, BORG_PROTO_MAX_MESSAGE_LEN + 1, m) == BORG_PROTO_ERR_LIMIT, "oversized input");
    free(big);
    free(m);
}

static void test_frames(void) {
    for (size_t i = 0; i < COUNT(FRAMES); i++) {
        borg_proto_status st = borg_proto_check_frame(FRAMES[i].kind, FRAMES[i].lane, FRAMES[i].len);
        CHECK(st == FRAMES[i].status, "frame kind 0x%02X lane %u len %zu: got %s", FRAMES[i].kind, FRAMES[i].lane,
              FRAMES[i].len, borg_proto_status_str(st));
    }
    CHECK(borg_proto_kind_lane(BORG_PROTO_KIND_BLOB_CHUNK_CMD) == BORG_PROTO_LANE_L3_BULK, "blob chunk lane");
    CHECK(borg_proto_kind_lane(BORG_PROTO_KIND_SESSION_SUMMARY) == BORG_PROTO_LANE_L2_BG_SUMMARY, "summary lane");
    CHECK(borg_proto_kind_is_command(BORG_PROTO_KIND_PING) == 1, "ping is a command");
    CHECK(borg_proto_kind_is_command(BORG_PROTO_KIND_PONG) == 0, "pong is an event");
    CHECK(borg_proto_kind_is_command(0) == BORG_PROTO_ERR_KIND, "kind 0 unknown");
}

static void test_encoder_bounds(void) {
    static uint8_t out[BORG_PROTO_MAX_MESSAGE_LEN];
    static const uint8_t long_text[65] = {0};
    static const uint8_t bad_utf8[2] = {0xC3, 0x28};
    size_t n;
    BorgProtoHello hello;
    memset(&hello, 0, sizeof hello);
    hello.client_version.ptr = long_text;
    hello.client_version.len = sizeof long_text;
    CHECK(borg_proto_encode_hello(&hello, out, sizeof out, &n) == BORG_PROTO_ERR_LIMIT, "encode str over max_len");
    hello.client_version.ptr = bad_utf8;
    hello.client_version.len = sizeof bad_utf8;
    CHECK(borg_proto_encode_hello(&hello, out, sizeof out, &n) == BORG_PROTO_ERR_UTF8, "encode invalid UTF-8");
    hello.client_version.ptr = NULL;
    CHECK(borg_proto_encode_hello(&hello, out, sizeof out, &n) == BORG_PROTO_ERR_ARG, "encode NULL slice");

    BorgProtoSubscribeSession sub;
    memset(&sub, 0, sizeof sub);
    sub.want_snapshot = 2;
    CHECK(borg_proto_encode_subscribe_session(&sub, out, sizeof out, &n) == BORG_PROTO_ERR_FORMAT, "encode bool 2");

    static BorgProtoSendPrompt prompt;
    prompt.attachments_count = 17;
    CHECK(borg_proto_encode_send_prompt(&prompt, out, sizeof out, &n) == BORG_PROTO_ERR_LIMIT, "encode list over max");

    BorgProtoGrantCredit credit = {BORG_PROTO_LANE_L3_BULK + 1, 0, 0};
    CHECK(borg_proto_encode_grant_credit(&credit, out, sizeof out, &n) == BORG_PROTO_ERR_FORMAT, "encode bad lane");

    static BorgProtoApproveAction approve;
    approve.confirmation_token.ptr = long_text;
    approve.confirmation_token.len = 15;
    CHECK(borg_proto_encode_approve_action(&approve, out, sizeof out, &n) == BORG_PROTO_ERR_FORMAT,
          "encode token under min_len");

    static BorgProtoRenderBlockCommit commit;
    CHECK(borg_proto_encode_render_block_commit(&commit, out, sizeof out, &n) == BORG_PROTO_ERR_ARG,
          "encode block without tag");

    BorgProtoPing ping = {UINT64_C(0xFEDCBA9876543210), 42}, back;
    CHECK(borg_proto_encode_ping(&ping, out, sizeof out, &n) == BORG_PROTO_OK, "encode ping");
    CHECK(borg_proto_decode_ping(out, n, &back) == BORG_PROTO_OK && back.nonce == ping.nonce &&
              back.sent_at_ms == 42, "ping round trip");
    BorgProtoPong pong;
    CHECK(borg_proto_decode_pong(out, n, &pong) == BORG_PROTO_ERR_KIND, "typed decode rejects other kinds");
    CHECK(borg_proto_encode_ping(&ping, NULL, 4, &n) == BORG_PROTO_ERR_ARG, "NULL out with capacity");
}

int main(void) {
    test_vectors();
    test_negatives();
    test_frames();
    test_encoder_bounds();
    printf("c: %zu vectors, %zu negatives, %zu frame checks, %zu assertions, %d failures\n", COUNT(VECTORS),
           COUNT(NEGATIVES), COUNT(FRAMES), checks, failures);
    return failures ? 1 : 0;
}
"""


# ------------------------------------------------------------------ TypeScript

TS_SCALAR = {"u8": "number", "u16": "number", "u32": "number", "i32": "number", "u64": "bigint", "bool": "boolean",
             "str": "string", "bytes": "Uint8Array"}


def ts_type(sch, f):
    if f.cat == "enum":
        t = f.type
    elif f.cat == "fixed":
        t = "Uint8Array"
    elif f.cat in ("struct", "union"):
        t = f.type
    else:
        t = TS_SCALAR[f.type]
    return f"{t}[]" if f.list else t


TS_RUNTIME = r"""
export class ProtoError extends Error {
  readonly status: Status;
  readonly statusName: StatusName;
  constructor(statusName: StatusName) {
    super(`borg_proto: ${statusName}`);
    this.name = "ProtoError";
    this.statusName = statusName;
    this.status = Status[statusName];
  }
}

const fail = (s: StatusName): never => {
  throw new ProtoError(s);
};

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;
const U64_MAX = (1n << 64n) - 1n;

class Writer {
  buf = new Uint8Array(256);
  len = 0;

  private reserve(n: number): number {
    if (this.len + n > this.buf.length) {
      const next = new Uint8Array(Math.max(this.buf.length * 2, this.len + n));
      next.set(this.buf.subarray(0, this.len));
      this.buf = next;
    }
    const at = this.len;
    this.len += n;
    return at;
  }

  private view(at: number, n: number): DataView {
    return new DataView(this.buf.buffer, this.buf.byteOffset + at, n);
  }

  raw(b: Uint8Array): void {
    const at = this.reserve(b.length);
    this.buf.set(b, at);
  }

  byte(v: number): void {
    const at = this.reserve(1);
    this.buf[at] = v;
  }

  key(id: number, wt: number): void {
    this.view(this.reserve(2), 2).setUint16(0, (id << 3) | wt, true);
  }

  uint(id: number, wt: number, v: number): void {
    const width = [1, 2, 4][wt]!;
    if (!Number.isInteger(v) || v < 0 || v >= 2 ** (8 * width)) fail("ERR_ARG");
    this.key(id, wt);
    const d = this.view(this.reserve(width), width);
    if (wt === 0) d.setUint8(0, v);
    else if (wt === 1) d.setUint16(0, v, true);
    else d.setUint32(0, v, true);
  }

  i32(id: number, v: number): void {
    if (!Number.isInteger(v) || v < -(2 ** 31) || v >= 2 ** 31) fail("ERR_ARG");
    this.key(id, 2);
    this.view(this.reserve(4), 4).setInt32(0, v, true);
  }

  u64(id: number, v: bigint): void {
    if (typeof v !== "bigint" || v < 0n || v > U64_MAX) fail("ERR_ARG");
    this.key(id, 3);
    this.view(this.reserve(8), 8).setBigUint64(0, v, true);
  }

  bool(id: number, v: boolean): void {
    if (typeof v !== "boolean") fail("ERR_ARG");
    this.key(id, 0);
    this.byte(v ? 1 : 0);
  }

  bytes(id: number, b: Uint8Array): void {
    this.key(id, 4);
    this.view(this.reserve(4), 4).setUint32(0, b.length, true);
    this.raw(b);
  }

  str(id: number, s: string, max: number): void {
    if (typeof s !== "string") fail("ERR_ARG");
    if (LONE_SURROGATE.test(s)) fail("ERR_UTF8");
    const b = textEncoder.encode(s);
    if (b.length > max) fail("ERR_LIMIT");
    this.bytes(id, b);
  }

  blob(id: number, b: Uint8Array, min: number, max: number): void {
    if (!(b instanceof Uint8Array)) fail("ERR_ARG");
    if (b.length > max) fail("ERR_LIMIT");
    if (b.length < min) fail("ERR_FORMAT");
    this.bytes(id, b);
  }

  array(id: number, b: Uint8Array, n: number): void {
    if (!(b instanceof Uint8Array)) fail("ERR_ARG");
    if (b.length !== n) fail("ERR_FORMAT");
    this.bytes(id, b);
  }

  begin(id: number): number {
    this.key(id, 4);
    return this.reserve(4);
  }

  end(at: number): void {
    this.view(at, 4).setUint32(0, this.len - at - 4, true);
  }

  finish(): Uint8Array {
    if (this.len > MAX_MESSAGE_LEN) fail("ERR_LIMIT");
    return this.buf.slice(0, this.len);
  }
}

interface Field {
  id: number;
  wt: number;
  b: Uint8Array;
}

const WIDTH = [1, 2, 4, 8];

class Reader {
  pos = 0;
  readonly b: Uint8Array;
  constructor(b: Uint8Array) {
    this.b = b;
  }

  more(): boolean {
    return this.pos < this.b.length;
  }

  private le(at: number, n: number): number {
    let v = 0;
    for (let i = n - 1; i >= 0; i--) v = v * 256 + this.b[at + i]!;
    return v;
  }

  next(): Field {
    const left = () => this.b.length - this.pos;
    if (left() < 2) fail("ERR_TRUNCATED");
    const key = this.le(this.pos, 2);
    this.pos += 2;
    const id = key >> 3;
    const wt = key & 7;
    if (id === 0 || wt > 4) fail("ERR_FORMAT");
    let n: number;
    if (wt === 4) {
      if (left() < 4) fail("ERR_TRUNCATED");
      n = this.le(this.pos, 4);
      this.pos += 4;
    } else {
      n = WIDTH[wt]!;
    }
    if (left() < n) fail("ERR_TRUNCATED");
    const b = this.b.subarray(this.pos, this.pos + n);
    this.pos += n;
    return { id, wt, b };
  }
}

const dv = (f: Field) => new DataView(f.b.buffer, f.b.byteOffset, f.b.byteLength);
const getU8 = (f: Field) => f.b[0]!;
const getU16 = (f: Field) => dv(f).getUint16(0, true);
const getU32 = (f: Field) => dv(f).getUint32(0, true);
const getI32 = (f: Field) => dv(f).getInt32(0, true);
const getU64 = (f: Field) => dv(f).getBigUint64(0, true);

function getBool(f: Field): boolean {
  if (f.b[0]! > 1) fail("ERR_FORMAT");
  return f.b[0] === 1;
}

function getBytes(f: Field, min: number, max: number): Uint8Array {
  if (f.b.length > max) fail("ERR_LIMIT");
  if (f.b.length < min) fail("ERR_FORMAT");
  return f.b.slice();
}

function getStr(f: Field, max: number): string {
  if (f.b.length > max) fail("ERR_LIMIT");
  try {
    return textDecoder.decode(f.b);
  } catch {
    return fail("ERR_UTF8");
  }
}

function getArray(f: Field, n: number): Uint8Array {
  if (f.b.length !== n) fail("ERR_FORMAT");
  return f.b.slice();
}

function expect(f: Field, wt: number, seen: unknown): void {
  if (f.wt !== wt) fail("ERR_FORMAT");
  if (seen !== undefined) fail("ERR_DUPLICATE");
}

function expectItem(f: Field, wt: number, count: number, max: number): void {
  if (f.wt !== wt) fail("ERR_FORMAT");
  if (count >= max) fail("ERR_LIMIT");
}

function preamble(b: Uint8Array): number {
  if (b.length > MAX_MESSAGE_LEN) fail("ERR_LIMIT");
  if (b.length < 2) fail("ERR_TRUNCATED");
  if (b[0] !== WIRE_VERSION) fail("ERR_VERSION");
  return b[1]!;
}

function start(kind: number): Writer {
  const w = new Writer();
  w.byte(WIRE_VERSION);
  w.byte(kind);
  return w;
}
"""


def ts_enc(sch, f, expr, o, ind):
    w = lambda s: o.append(ind + s)
    if f.cat == "int":
        if f.type == "u64":
            w(f"w.u64({f.id}, {expr});")
        elif f.type == "i32":
            w(f"w.i32({f.id}, {expr});")
        else:
            w(f"w.uint({f.id}, {f.wt}, {expr});")
    elif f.cat == "enum":
        if sch.closed(f.type):
            vals = ", ".join(str(v) for _, v in sch.enums[f.type]["values"])
            w(f"if (![{vals}].includes({expr})) fail(\"ERR_FORMAT\");")
        w(f"w.uint({f.id}, 0, {expr});")
    elif f.cat == "bool":
        w(f"w.bool({f.id}, {expr});")
    elif f.cat == "str":
        w(f"w.str({f.id}, {expr}, {f.max_len});")
    elif f.cat == "bytes":
        w(f"w.blob({f.id}, {expr}, {f.min_len}, {f.max_len});")
    elif f.cat == "fixed":
        w(f"w.array({f.id}, {expr}, {f.n});")
    else:
        w("{")
        w(f"  const at = w.begin({f.id});")
        w(f"  enc{f.type}(w, {expr});")
        w("  w.end(at);")
        w("}")


def ts_dec(sch, f):
    if f.cat == "int":
        return {"u8": "getU8(f)", "u16": "getU16(f)", "u32": "getU32(f)", "i32": "getI32(f)", "u64": "getU64(f)"}[f.type]
    if f.cat == "enum":
        if sch.closed(f.type):
            vals = ", ".join(str(v) for _, v in sch.enums[f.type]["values"])
            return f"([{vals}].includes(getU8(f)) ? getU8(f) : fail(\"ERR_FORMAT\")) as {f.type}"
        return "getU8(f)"
    if f.cat == "bool":
        return "getBool(f)"
    if f.cat == "str":
        return f"getStr(f, {f.max_len})"
    if f.cat == "bytes":
        return f"getBytes(f, {f.min_len}, {f.max_len})"
    if f.cat == "fixed":
        return f"getArray(f, {f.n})"
    return f"dec{f.type}(f.b)"


def ts_source(sch):
    o = []
    w = o.append
    w("// Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit.")
    w("// Borg Protocol v2 binary codec for the web client and React Native (no dependencies).")
    w("")
    w(f"export const WIRE_VERSION = {sch.wire_version};")
    w(f"export const MAX_MESSAGE_LEN = {sch.max_message_len};")
    w(f"export const BULK_MAX_MESSAGE_LEN = {sch.bulk_max};")
    w("")
    w("export const Status = {")
    for n, v in sch.status:
        w(f"  {n}: {v},")
    w("} as const;")
    w("export type StatusName = keyof typeof Status;")
    w("export type Status = (typeof Status)[StatusName];")
    for name, e in sch.enums.items():
        w("")
        w(f"export const {name} = {{")
        for vn, vv in e["values"]:
            w(f"  {vn}: {vv},")
        w("} as const;")
        if e.get("closed"):
            w(f"export type {name} = (typeof {name})[keyof typeof {name}];")
        else:
            w(f"/** Open enum: values unknown to this build are preserved as plain numbers. */")
            w(f"export type {name} = number;")
    w("")
    w("export const MsgKind = {")
    for m in sch.messages:
        w(f"  {m['type']}: 0x{m['kind']:02X},")
    w("} as const;")
    w("export type MsgKindName = keyof typeof MsgKind;")
    w("")
    w("/** Mandatory QoS lane of every MsgKind (frame header byte 1). */")
    w("export const MSG_LANE: Readonly<Record<number, Lane>> = {")
    for m in sch.messages:
        w(f"  0x{m['kind']:02X}: {sch.lanes[m['lane']]},")
    w("};")
    w("")
    w("export const COMMAND_KINDS: ReadonlySet<number> = new Set([")
    w("  " + ", ".join(f"0x{m['kind']:02X}" for m in sch.messages if m["direction"] == "client_to_daemon") + ",")
    w("]);")
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            w(f"export type {n} =")
            for v in sch.unions[n]["variants"]:
                w(f'  | {{ tag: "{v["name"]}"; value: {v["type"]} }}')
            w('  | { tag: "Unknown"; unknownTag: number; raw: Uint8Array };')
            continue
        w(f"export interface {n} {{")
        for f in sch.structs[n]:
            w(f"  {camel(f.name)}{'?' if f.optional else ''}: {ts_type(sch, f)};")
        w("}")
    w("")
    w("export type Message =")
    for m in sch.messages:
        w(f'  | {{ kind: "{m["type"]}"; msg: {m["type"]} }}' + (";" if m is sch.messages[-1] else ""))
    o.extend(TS_RUNTIME.rstrip("\n").split("\n"))
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            vs = sch.unions[n]["variants"]
            w(f"function enc{n}(w: Writer, v: {n}): void {{")
            w("  switch (v.tag) {")
            for var in vs:
                w(f'    case "{var["name"]}": {{')
                w(f"      const at = w.begin({var['tag']});")
                w(f"      enc{var['type']}(w, v.value);")
                w("      w.end(at);")
                w("      return;")
                w("    }")
            w('    case "Unknown":')
            tags = ", ".join(str(v["tag"]) for v in vs)
            w(f"      if (!Number.isInteger(v.unknownTag) || v.unknownTag < 1 || v.unknownTag > {MAX_FIELD_ID} || [{tags}].includes(v.unknownTag)) fail(\"ERR_ARG\");")
            w("      w.bytes(v.unknownTag, v.raw);")
            w("      return;")
            w("    default:")
            w('      fail("ERR_ARG");')
            w("  }")
            w("}")
            w("")
            w(f"function dec{n}(b: Uint8Array): {n} {{")
            w("  const r = new Reader(b);")
            w("  const f = r.next();")
            w('  if (f.wt !== 4 || r.more()) fail("ERR_FORMAT");')
            w("  switch (f.id) {")
            for var in vs:
                w(f'    case {var["tag"]}: return {{ tag: "{var["name"]}", value: dec{var["type"]}(f.b) }};')
            w('    default: return { tag: "Unknown", unknownTag: f.id, raw: f.b.slice() };')
            w("  }")
            w("}")
            continue
        fields = sch.structs[n]
        w(f"function enc{n}(w: Writer, v: {n}): void {{")
        for f in fields:
            x = f"v.{camel(f.name)}"
            if f.list:
                w(f'  if ({x}.length > {f.max_count}) fail("ERR_LIMIT");')
                w(f"  for (const x of {x}) {{")
                ts_enc(sch, f, "x", o, "    ")
                w("  }")
            elif f.optional:
                w(f"  if ({x} !== undefined) {{")
                ts_enc(sch, f, x, o, "    ")
                w("  }")
            else:
                ts_enc(sch, f, x, o, "  ")
        w("}")
        w("")
        w(f"function dec{n}(b: Uint8Array): {n} {{")
        w("  const r = new Reader(b);")
        for f in fields:
            base = ts_type(sch, f)
            if f.list:
                w(f"  const f{f.id}: {base} = [];")
            else:
                w(f"  let f{f.id}: {base} | undefined;")
        w("  while (r.more()) {")
        w("    const f = r.next();")
        w("    switch (f.id) {")
        for f in fields:
            w(f"      case {f.id}:")
            if f.list:
                w(f"        expectItem(f, {f.wt}, f{f.id}.length, {f.max_count});")
                w(f"        f{f.id}.push({ts_dec(sch, f)});")
            else:
                w(f"        expect(f, {f.wt}, f{f.id});")
                w(f"        f{f.id} = {ts_dec(sch, f)};")
            w("        break;")
        w("    }")
        w("  }")
        req = [f for f in fields if f.required]
        if req:
            cond = " || ".join(f"f{f.id} === undefined" for f in req)
            w(f'  if ({cond}) return fail("ERR_MISSING");')
        inner = ", ".join(f"{camel(f.name)}: f{f.id}" for f in fields if not f.optional)
        w(f"  const out: {n} = {{ {inner} }};" if inner else f"  const out: {n} = {{}};")
        for f in fields:
            if f.optional:
                w(f"  if (f{f.id} !== undefined) out.{camel(f.name)} = f{f.id};")
        w("  return out;")
        w("}")
    for m in sch.messages:
        t = m["type"]
        w("")
        w(f"export function encode{t}(v: {t}): Uint8Array {{")
        w(f"  const w = start(0x{m['kind']:02X});")
        w(f"  enc{t}(w, v);")
        w("  return w.finish();")
        w("}")
        w("")
        w(f"export function decode{t}(b: Uint8Array): {t} {{")
        w(f'  if (preamble(b) !== 0x{m["kind"]:02X}) fail("ERR_KIND");')
        w(f"  return dec{t}(b.subarray(2));")
        w("}")
    w("")
    w("/** Validates length, wire version and kind; returns the MsgKind. */")
    w("export function peek(b: Uint8Array): number {")
    w("  const kind = preamble(b);")
    w('  if (MSG_LANE[kind] === undefined) fail("ERR_KIND");')
    w("  return kind;")
    w("}")
    w("")
    w("export function encodeMessage(m: Message): Uint8Array {")
    w("  switch (m.kind) {")
    for m in sch.messages:
        w(f'    case "{m["type"]}": return encode{m["type"]}(m.msg);')
    w('    default: return fail("ERR_KIND");')
    w("  }")
    w("}")
    w("")
    w("export function decodeMessage(b: Uint8Array): Message {")
    w("  const body = b.subarray(2);")
    w("  switch (peek(b)) {")
    for m in sch.messages:
        w(f'    case 0x{m["kind"]:02X}: return {{ kind: "{m["type"]}", msg: dec{m["type"]}(body) }};')
    w('    default: return fail("ERR_KIND");')
    w("  }")
    w("}")
    w("")
    w("/** Frame invariant: known kind, its mandatory lane, and the lane's payload cap. */")
    w("export function checkFrame(kind: number, lane: number, payloadLen: number): Status {")
    w("  const want = MSG_LANE[kind];")
    w("  if (want === undefined) return Status.ERR_KIND;")
    w("  if (lane !== want) return Status.ERR_LANE;")
    w("  if (payloadLen > (lane === 3 ? BULK_MAX_MESSAGE_LEN : MAX_MESSAGE_LEN)) return Status.ERR_LIMIT;")
    w("  return Status.OK;")
    w("}")
    return "\n".join(o) + "\n"


TS_TEST = r"""// Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit.
// Golden-vector check of the TypeScript codec: bun proto/gen/ts/test_borg_proto.ts
import { readFileSync } from "node:fs";
import * as P from "./borg_proto.ts";

interface Vectors {
  vectors: { name: string; kind: number; hex: string; ext_hex: string; json: unknown }[];
  negatives: { name: string; hex: string; status: P.StatusName }[];
  frames: { kind: number; lane: number; len: number; status: P.StatusName }[];
}

const data: Vectors = JSON.parse(readFileSync(new URL("../vectors.json", import.meta.url), "utf8"));
const unhex = (h: string) => Uint8Array.from(h.match(/../g) ?? [], (x) => parseInt(x, 16));
const hex = (b: Uint8Array) => Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");

function canon(x: unknown): unknown {
  if (typeof x === "bigint") return x.toString();
  if (x instanceof Uint8Array) return hex(x);
  if (Array.isArray(x)) return x.map(canon);
  if (x !== null && typeof x === "object") {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(x).sort()) {
      const v = (x as Record<string, unknown>)[k];
      if (v !== undefined) out[k] = canon(v);
    }
    return out;
  }
  return x;
}

const statusOf = (f: () => unknown): P.StatusName => {
  try {
    f();
    return "OK";
  } catch (e) {
    if (e instanceof P.ProtoError) return e.statusName;
    throw e;
  }
};

let failures = 0;
let checks = 0;
const check = (ok: boolean, what: string) => {
  checks++;
  if (!ok) {
    failures++;
    console.error(`FAIL ${what}`);
  }
};

for (const v of data.vectors) {
  const bytes = unhex(v.hex);
  const m = P.decodeMessage(bytes);
  check(P.MsgKind[m.kind] === v.kind, `${v.name}: kind`);
  check(hex(P.encodeMessage(m)) === v.hex, `${v.name}: re-encode`);
  check(JSON.stringify(canon(m.msg)) === JSON.stringify(canon(v.json)), `${v.name}: decoded value`);
  check(hex(P.encodeMessage(P.decodeMessage(unhex(v.ext_hex)))) === v.hex, `${v.name}: unknown fields skipped`);
  check(P.checkFrame(v.kind, P.MSG_LANE[v.kind]!, bytes.length) === P.Status.OK, `${v.name}: lane cap`);
  for (let k = 0; k < bytes.length; k++) {
    const prefix = bytes.slice(0, k);
    const st = statusOf(() => P.decodeMessage(prefix));
    if (st === "OK") check(hex(P.encodeMessage(P.decodeMessage(prefix))) === hex(prefix), `${v.name}: prefix ${k}`);
  }
}
for (const n of data.negatives) {
  const st = statusOf(() => P.decodeMessage(unhex(n.hex)));
  check(st === n.status, `${n.name}: got ${st} want ${n.status}`);
}
for (const f of data.frames) {
  check(P.checkFrame(f.kind, f.lane, f.len) === P.Status[f.status], `frame ${f.kind}/${f.lane}/${f.len}`);
}
const big = new Uint8Array(P.MAX_MESSAGE_LEN + 1);
big[0] = P.WIRE_VERSION;
big[1] = P.MsgKind.Ping;
check(statusOf(() => P.decodeMessage(big)) === "ERR_LIMIT", "oversized input");
const ping: P.Ping = { nonce: 0xfedcba9876543210n, sentAtMs: 42n };
check(statusOf(() => P.decodePong(P.encodePing(ping))) === "ERR_KIND", "typed decode rejects other kinds");
check(statusOf(() => P.encodePing({ nonce: -1n, sentAtMs: 0n })) === "ERR_ARG", "u64 range");
check(statusOf(() => P.encodeFocusSession({ sessionId: new Uint8Array(15) })) === "ERR_FORMAT", "fixed length");
check(statusOf(() => P.encodeGrantCredit({ lane: 4 as P.Lane, creditBytes: 0, creditFrames: 0 })) === "ERR_FORMAT",
  "closed enum");
check(statusOf(() => encodeMarkdownCommit("\uD800")) === "ERR_UTF8", "lone surrogate");

function encodeMarkdownCommit(text: string): Uint8Array {
  return P.encodeRenderBlockCommit({
    sessionId: new Uint8Array(16), blockId: 1n, seq: 2n, turnId: 3n, block: { tag: "Markdown", value: { text } },
  });
}
console.log(`ts: ${data.vectors.length} vectors, ${data.negatives.length} negatives, ${data.frames.length} frame checks, ${checks} assertions, ${failures} failures`);
process.exit(failures ? 1 : 0);
"""


# ------------------------------------------------------------------ Swift

SW_SCALAR = {"u8": "UInt8", "u16": "UInt16", "u32": "UInt32", "i32": "Int32", "u64": "UInt64", "bool": "Bool",
             "str": "String", "bytes": "[UInt8]"}


SWIFT_KEYWORDS = {"associatedtype", "class", "deinit", "enum", "extension", "fileprivate", "func", "import", "init",
                  "inout", "internal", "let", "open", "operator", "private", "protocol", "public", "rethrows",
                  "static", "struct", "subscript", "typealias", "var", "break", "case", "continue", "default",
                  "defer", "do", "else", "fallthrough", "for", "guard", "if", "in", "repeat", "return", "switch",
                  "where", "while", "as", "catch", "false", "is", "nil", "super", "self", "Self", "throw",
                  "throws", "true", "try", "Any", "Type", "Protocol"}


def sw_id(name):
    return f"`{name}`" if name in SWIFT_KEYWORDS else name


def lower_camel(name):
    return camel(name.lower()) if name.isupper() or "_" in name else name[:1].lower() + name[1:]


def sw_type(sch, f, elem=False):
    if f.cat in ("enum", "struct", "union"):
        t = f.type
    elif f.cat == "fixed":
        t = "[UInt8]"
    else:
        t = SW_SCALAR[f.type]
    return t if elem or not f.list else f"[{t}]"


SW_RUNTIME = r"""
public struct ProtoError: Error, Sendable, Hashable {
    public let status: ProtoStatus
    public init(_ status: ProtoStatus) { self.status = status }
}

struct ProtoWriter {
    var buf: [UInt8] = []

    mutating func le(_ v: UInt64, _ n: Int) {
        for i in 0..<n { buf.append(UInt8(truncatingIfNeeded: v >> (8 * UInt64(i)))) }
    }

    mutating func key(_ id: Int, _ wt: Int) { le(UInt64(id << 3 | wt), 2) }

    mutating func fixed(_ id: Int, _ wt: Int, _ v: UInt64) {
        key(id, wt)
        le(v, [1, 2, 4, 8][wt])
    }

    mutating func bool(_ id: Int, _ v: Bool) { fixed(id, 0, v ? 1 : 0) }

    mutating func bytes(_ id: Int, _ b: [UInt8]) {
        key(id, 4)
        le(UInt64(b.count), 4)
        buf.append(contentsOf: b)
    }

    mutating func str(_ id: Int, _ s: String, _ max: Int) throws {
        let b = Array(s.utf8)
        if b.count > max { throw ProtoError(.errLimit) }
        bytes(id, b)
    }

    mutating func blob(_ id: Int, _ b: [UInt8], _ min: Int, _ max: Int) throws {
        if b.count > max { throw ProtoError(.errLimit) }
        if b.count < min { throw ProtoError(.errFormat) }
        bytes(id, b)
    }

    mutating func array(_ id: Int, _ b: [UInt8], _ n: Int) throws {
        if b.count != n { throw ProtoError(.errFormat) }
        bytes(id, b)
    }

    mutating func begin(_ id: Int) -> Int {
        key(id, 4)
        let at = buf.count
        le(0, 4)
        return at
    }

    mutating func end(_ at: Int) {
        let n = UInt64(buf.count - at - 4)
        for i in 0..<4 { buf[at + i] = UInt8(truncatingIfNeeded: n >> (8 * UInt64(i))) }
    }

    func finish() throws -> [UInt8] {
        if buf.count > borgProtoMaxMessageLen { throw ProtoError(.errLimit) }
        return buf
    }
}

struct ProtoField {
    let id: Int
    let wt: Int
    let bytes: ArraySlice<UInt8>

    var le: UInt64 {
        var v: UInt64 = 0
        for b in bytes.reversed() { v = v << 8 | UInt64(b) }
        return v
    }

    func expect(_ wt: Int, _ unseen: Bool) throws {
        if self.wt != wt { throw ProtoError(.errFormat) }
        if !unseen { throw ProtoError(.errDuplicate) }
    }

    func expectItem(_ wt: Int, _ count: Int, _ max: Int) throws {
        if self.wt != wt { throw ProtoError(.errFormat) }
        if count >= max { throw ProtoError(.errLimit) }
    }

    func bool() throws -> Bool {
        let b = bytes[bytes.startIndex]
        if b > 1 { throw ProtoError(.errFormat) }
        return b == 1
    }

    func blob(_ min: Int, _ max: Int) throws -> [UInt8] {
        if bytes.count > max { throw ProtoError(.errLimit) }
        if bytes.count < min { throw ProtoError(.errFormat) }
        return Array(bytes)
    }

    func array(_ n: Int) throws -> [UInt8] {
        if bytes.count != n { throw ProtoError(.errFormat) }
        return Array(bytes)
    }

    func str(_ max: Int) throws -> String {
        if bytes.count > max { throw ProtoError(.errLimit) }
        if !protoValidUTF8(bytes) { throw ProtoError(.errUtf8) }
        return String(decoding: bytes, as: UTF8.self)
    }
}

/// Strict UTF-8 (no overlongs, surrogates or code points above U+10FFFF), matching every other codec.
func protoValidUTF8(_ s: ArraySlice<UInt8>) -> Bool {
    var i = s.startIndex
    while i < s.endIndex {
        let c = s[i]
        if c < 0x80 { i += 1; continue }
        var k: Int
        var cp: UInt32
        switch c {
        case 0xC2...0xDF: k = 1; cp = UInt32(c & 0x1F)
        case 0xE0...0xEF: k = 2; cp = UInt32(c & 0x0F)
        case 0xF0...0xF4: k = 3; cp = UInt32(c & 0x07)
        default: return false
        }
        if s.endIndex - i - 1 < k { return false }
        for j in 1...k {
            let b = s[i + j]
            if b & 0xC0 != 0x80 { return false }
            cp = cp << 6 | UInt32(b & 0x3F)
        }
        if (k == 2 && cp < 0x800) || (k == 3 && cp < 0x10000) || cp > 0x10FFFF || (0xD800...0xDFFF).contains(cp) {
            return false
        }
        i += k + 1
    }
    return true
}

struct ProtoReader {
    let b: ArraySlice<UInt8>
    var pos: Int

    init(_ b: ArraySlice<UInt8>) {
        self.b = b
        pos = b.startIndex
    }

    var more: Bool { pos < b.endIndex }

    private func le(_ at: Int, _ n: Int) -> UInt64 {
        var v: UInt64 = 0
        for i in stride(from: n - 1, through: 0, by: -1) { v = v << 8 | UInt64(b[at + i]) }
        return v
    }

    mutating func next() throws -> ProtoField {
        if b.endIndex - pos < 2 { throw ProtoError(.errTruncated) }
        let key = Int(le(pos, 2))
        pos += 2
        let id = key >> 3, wt = key & 7
        if id == 0 || wt > 4 { throw ProtoError(.errFormat) }
        var n: UInt64
        if wt == 4 {
            if b.endIndex - pos < 4 { throw ProtoError(.errTruncated) }
            n = le(pos, 4)
            pos += 4
        } else {
            n = UInt64([1, 2, 4, 8][wt])
        }
        if UInt64(b.endIndex - pos) < n { throw ProtoError(.errTruncated) }
        let field = ProtoField(id: id, wt: wt, bytes: b[pos..<(pos + Int(n))])
        pos += Int(n)
        return field
    }
}

func protoClosed<E>(_ v: E?) throws -> E {
    guard let v else { throw ProtoError(.errFormat) }
    return v
}

func protoPreamble(_ b: [UInt8]) throws -> UInt8 {
    if b.count > borgProtoMaxMessageLen { throw ProtoError(.errLimit) }
    if b.count < 2 { throw ProtoError(.errTruncated) }
    if b[0] != borgProtoWireVersion { throw ProtoError(.errVersion) }
    return b[1]
}
"""


def sw_enc(sch, f, expr, o, ind):
    w = lambda s: o.append(ind + s)
    if f.cat == "int":
        val = f"UInt64(UInt32(bitPattern: {expr}))" if f.type == "i32" else f"UInt64({expr})"
        w(f"w.fixed({f.id}, {f.wt}, {val})")
    elif f.cat == "enum":
        w(f"w.fixed({f.id}, 0, UInt64({expr}.rawValue))")
    elif f.cat == "bool":
        w(f"w.bool({f.id}, {expr})")
    elif f.cat == "str":
        w(f"try w.str({f.id}, {expr}, {f.max_len})")
    elif f.cat == "bytes":
        w(f"try w.blob({f.id}, {expr}, {f.min_len}, {f.max_len})")
    elif f.cat == "fixed":
        w(f"try w.array({f.id}, {expr}, {f.n})")
    else:
        w(f"let at{f.id} = w.begin({f.id})")
        w(f"try {expr}.encodeFields(into: &w)")
        w(f"w.end(at{f.id})")


def sw_dec(sch, f):
    if f.cat == "int":
        t = SW_SCALAR[f.type]
        if f.type == "i32":
            return "Int32(bitPattern: UInt32(truncatingIfNeeded: f.le))"
        return f"{t}(truncatingIfNeeded: f.le)"
    if f.cat == "enum":
        if sch.closed(f.type):
            return f"try protoClosed({f.type}(rawValue: UInt8(truncatingIfNeeded: f.le)))"
        return f"{f.type}(rawValue: UInt8(truncatingIfNeeded: f.le))"
    if f.cat == "bool":
        return "try f.bool()"
    if f.cat == "str":
        return f"try f.str({f.max_len})"
    if f.cat == "bytes":
        return f"try f.blob({f.min_len}, {f.max_len})"
    if f.cat == "fixed":
        return f"try f.array({f.n})"
    return f"try {f.type}.decodeFields(f.bytes)"


def swift_source(sch):
    o = []
    w = o.append
    w("// Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit.")
    w("// Borg Protocol v2 codec for Swift 6 (iOS, macOS). Sendable value types, no Foundation.")
    w("")
    w(f"public let borgProtoWireVersion: UInt8 = {sch.wire_version}")
    w(f"public let borgProtoMaxMessageLen = {sch.max_message_len}")
    w(f"public let borgProtoBulkMaxMessageLen = {sch.bulk_max}")
    w("")
    w("public enum ProtoStatus: Int32, Sendable {")
    for n, v in sch.status:
        w(f"    case {lower_camel(n)} = {v}")
    w("}")
    for name, e in sch.enums.items():
        w("")
        if e.get("closed"):
            w(f"public enum {name}: UInt8, Sendable, Hashable {{")
            for vn, vv in e["values"]:
                w(f"    case {sw_id(lower_camel(vn))} = {vv}")
            w("}")
            continue
        w(f"/// Open enum: values unknown to this build are kept in rawValue.")
        w(f"public struct {name}: RawRepresentable, Sendable, Hashable {{")
        w("    public var rawValue: UInt8")
        w("    public init(rawValue: UInt8) { self.rawValue = rawValue }")
        for vn, vv in e["values"]:
            w(f"    public static let {sw_id(lower_camel(vn))} = {name}(rawValue: {vv})")
        w("}")
    w("")
    w("public enum MsgKind {")
    for m in sch.messages:
        w(f"    public static let {lower_camel(m['type'])}: UInt8 = 0x{m['kind']:02X}")
    w("")
    w("    /// Mandatory QoS lane of a MsgKind, nil for unknown kinds.")
    w("    public static func lane(of kind: UInt8) -> Lane? {")
    w("        switch kind {")
    for lane, val in sch.lanes.items():
        ks = [m for m in sch.messages if m["lane"] == lane]
        w(f"        case {', '.join('0x%02X' % m['kind'] for m in ks)}: return .{lower_camel(lane)}")
    w("        default: return nil")
    w("        }")
    w("    }")
    w("")
    w("    /// Frame invariant: known kind, its mandatory lane and the lane's payload cap.")
    w("    public static func checkFrame(kind: UInt8, lane: UInt8, payloadLen: Int) -> ProtoStatus {")
    w("        guard let want = self.lane(of: kind) else { return .errKind }")
    w("        if lane != want.rawValue { return .errLane }")
    w("        if payloadLen > (lane == 3 ? borgProtoBulkMaxMessageLen : borgProtoMaxMessageLen) { return .errLimit }")
    w("        return .ok")
    w("    }")
    w("}")
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            w(f"public enum {n}: Sendable, Hashable {{")
            for v in sch.unions[n]["variants"]:
                w(f"    case {sw_id(lower_camel(v['name']))}({v['type']})")
            w("    case unknown(tag: UInt16, raw: [UInt8])")
            w("}")
            continue
        fields = sch.structs[n]
        w(f"public struct {n}: Sendable, Hashable {{")
        for f in fields:
            w(f"    public var {sw_id(camel(f.name))}: {sw_type(sch, f)}{'?' if f.optional else ''}")
        params = []
        for f in fields:
            t = sw_type(sch, f)
            dflt = " = nil" if f.optional else (" = []" if f.list else "")
            params.append(f"{sw_id(camel(f.name))}: {t}{'?' if f.optional else ''}{dflt}")
        w("")
        w(f"    public init({', '.join(params)}) {{")
        for f in fields:
            w(f"        self.{sw_id(camel(f.name))} = {sw_id(camel(f.name))}")
        w("    }")
        w("}")
    w("")
    w("public enum Message: Sendable, Hashable {")
    for m in sch.messages:
        w(f"    case {lower_camel(m['type'])}({m['type']})")
    w("")
    w("    public var kind: UInt8 {")
    w("        switch self {")
    for m in sch.messages:
        w(f"        case .{lower_camel(m['type'])}: return 0x{m['kind']:02X}")
    w("        }")
    w("    }")
    w("")
    w("    public func encoded() throws -> [UInt8] {")
    w("        switch self {")
    for m in sch.messages:
        w(f"        case .{lower_camel(m['type'])}(let v): return try v.encoded()")
    w("        }")
    w("    }")
    w("")
    w("    public init(decoding b: [UInt8]) throws {")
    w("        let body = b.dropFirst(2)")
    w("        switch try protoPreamble(b) {")
    for m in sch.messages:
        w(f"        case 0x{m['kind']:02X}: self = .{lower_camel(m['type'])}(try {m['type']}.decodeFields(body))")
    w("        default: throw ProtoError(.errKind)")
    w("        }")
    w("    }")
    w("}")
    o.extend(SW_RUNTIME.rstrip("\n").split("\n"))
    for n in sch.ordered_types():
        w("")
        w(f"extension {n} {{")
        if n in sch.unions:
            vs = sch.unions[n]["variants"]
            w("    func encodeFields(into w: inout ProtoWriter) throws {")
            w("        switch self {")
            for v in vs:
                w(f"        case .{lower_camel(v['name'])}(let x):")
                w(f"            let at = w.begin({v['tag']})")
                w("            try x.encodeFields(into: &w)")
                w("            w.end(at)")
            tags = ", ".join(str(v["tag"]) for v in vs)
            w("        case .unknown(let tag, let raw):")
            w(f"            if tag == 0 || tag > {MAX_FIELD_ID} || [{tags}].contains(tag) {{ throw ProtoError(.errArg) }}")
            w("            w.bytes(Int(tag), raw)")
            w("        }")
            w("    }")
            w("")
            w(f"    static func decodeFields(_ b: ArraySlice<UInt8>) throws -> {n} {{")
            w("        var r = ProtoReader(b)")
            w("        let f = try r.next()")
            w("        if f.wt != 4 || r.more { throw ProtoError(.errFormat) }")
            w("        switch f.id {")
            for v in vs:
                w(f"        case {v['tag']}: return .{lower_camel(v['name'])}(try {v['type']}.decodeFields(f.bytes))")
            w("        default: return .unknown(tag: UInt16(f.id), raw: Array(f.bytes))")
            w("        }")
            w("    }")
            w("}")
            continue
        fields = sch.structs[n]
        w("    func encodeFields(into w: inout ProtoWriter) throws {")
        for f in fields:
            x = sw_id(camel(f.name))
            if f.list:
                w(f"        if {x}.count > {f.max_count} {{ throw ProtoError(.errLimit) }}")
                w(f"        for x in {x} {{")
                sw_enc(sch, f, "x", o, "            ")
                w("        }")
            elif f.optional:
                w(f"        if let x = {x} {{")
                sw_enc(sch, f, "x", o, "            ")
                w("        }")
            else:
                sw_enc(sch, f, x, o, "        ")
        if not fields:
            w("        _ = w")
        w("    }")
        w("")
        w(f"    static func decodeFields(_ b: ArraySlice<UInt8>) throws -> {n} {{")
        w("        var r = ProtoReader(b)")
        for f in fields:
            if f.list:
                w(f"        var f{f.id}: {sw_type(sch, f)} = []")
            else:
                w(f"        var f{f.id}: {sw_type(sch, f)}? = nil")
        w("        while r.more {")
        w("            let f = try r.next()")
        w("            switch f.id {")
        for f in fields:
            w(f"            case {f.id}:")
            if f.list:
                w(f"                try f.expectItem({f.wt}, f{f.id}.count, {f.max_count})")
                w(f"                f{f.id}.append({sw_dec(sch, f)})")
            else:
                w(f"                try f.expect({f.wt}, f{f.id} == nil)")
                w(f"                f{f.id} = {sw_dec(sch, f)}")
        w("            default: break")
        w("            }")
        w("        }")
        req = [f for f in fields if f.required]
        if req:
            w(f"        guard {', '.join(f'let v{f.id} = f{f.id}' for f in req)} else {{ throw ProtoError(.errMissing) }}")
        args = ", ".join(f"{sw_id(camel(f.name))}: {'v' if f.required else 'f'}{f.id}" for f in fields)
        w(f"        return {n}({args})")
        w("    }")
        m = sch.by_type.get(n)
        if m:
            w("")
            w("    public func encoded() throws -> [UInt8] {")
            w(f"        var w = ProtoWriter(buf: [borgProtoWireVersion, 0x{m['kind']:02X}])")
            w("        try encodeFields(into: &w)")
            w("        return try w.finish()")
            w("    }")
            w("")
            w("    public init(decoding b: [UInt8]) throws {")
            w(f"        if try protoPreamble(b) != 0x{m['kind']:02X} {{ throw ProtoError(.errKind) }}")
            w(f"        self = try {n}.decodeFields(b.dropFirst(2))")
            w("    }")
        w("}")
    return "\n".join(o) + "\n"


# ------------------------------------------------------------------ Kotlin

KT_SCALAR = {"u8": "UByte", "u16": "UShort", "u32": "UInt", "i32": "Int", "u64": "ULong", "bool": "Boolean",
             "str": "String", "bytes": "Bytes"}


def kt_type(sch, f, elem=False):
    if f.cat in ("enum", "struct", "union"):
        t = f.type
    elif f.cat == "fixed":
        t = "Bytes"
    else:
        t = KT_SCALAR[f.type]
    return t if elem or not f.list else f"List<{t}>"


KT_RUNTIME = r"""
class ProtoException(val status: ProtoStatus) : Exception("borg_proto: $status")

private fun fail(status: ProtoStatus): Nothing = throw ProtoException(status)

/** Immutable byte string with value equality (ByteArray compares by identity). */
class Bytes(bytes: ByteArray) {
    private val data: ByteArray = bytes.copyOf()
    val size: Int get() = data.size
    operator fun get(index: Int): Byte = data[index]
    fun toByteArray(): ByteArray = data.copyOf()
    internal fun writeTo(w: ProtoWriter) = w.raw(data)
    override fun equals(other: Any?): Boolean = other is Bytes && data.contentEquals(other.data)
    override fun hashCode(): Int = data.contentHashCode()
    override fun toString(): String = data.joinToString("") { "%02x".format(it) }
}

private val WIDTH = intArrayOf(1, 2, 4, 8)

internal class ProtoWriter(kind: Int) {
    private var buf = ByteArray(256)
    private var len = 0

    init {
        le(WIRE_VERSION.toLong(), 1)
        le(kind.toLong(), 1)
    }

    private fun reserve(n: Int): Int {
        if (len + n > buf.size) buf = buf.copyOf(maxOf(buf.size * 2, len + n))
        val at = len
        len += n
        return at
    }

    fun raw(b: ByteArray) {
        val at = reserve(b.size)
        b.copyInto(buf, at)
    }

    private fun le(v: Long, n: Int) {
        val at = reserve(n)
        for (i in 0 until n) buf[at + i] = (v ushr (8 * i)).toByte()
    }

    private fun key(id: Int, wt: Int) = le(((id shl 3) or wt).toLong(), 2)

    fun fixed(id: Int, wt: Int, v: Long) {
        key(id, wt)
        le(v, WIDTH[wt])
    }

    fun bool(id: Int, v: Boolean) = fixed(id, 0, if (v) 1L else 0L)

    fun bytes(id: Int, b: Bytes) {
        key(id, 4)
        le(b.size.toLong(), 4)
        b.writeTo(this)
    }

    fun str(id: Int, s: String, max: Int) {
        val b = try {
            Charsets.UTF_8.newEncoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
                .encode(CharBuffer.wrap(s))
        } catch (e: CharacterCodingException) {
            fail(ProtoStatus.ERR_UTF8)
        }
        val out = ByteArray(b.remaining())
        b.get(out)
        if (out.size > max) fail(ProtoStatus.ERR_LIMIT)
        key(id, 4)
        le(out.size.toLong(), 4)
        raw(out)
    }

    fun blob(id: Int, b: Bytes, min: Int, max: Int) {
        if (b.size > max) fail(ProtoStatus.ERR_LIMIT)
        if (b.size < min) fail(ProtoStatus.ERR_FORMAT)
        bytes(id, b)
    }

    fun array(id: Int, b: Bytes, n: Int) {
        if (b.size != n) fail(ProtoStatus.ERR_FORMAT)
        bytes(id, b)
    }

    fun begin(id: Int): Int {
        key(id, 4)
        val at = len
        le(0, 4)
        return at
    }

    fun end(at: Int) {
        val n = len - at - 4
        for (i in 0 until 4) buf[at + i] = (n ushr (8 * i)).toByte()
    }

    fun finish(): ByteArray {
        if (len > MAX_MESSAGE_LEN) fail(ProtoStatus.ERR_LIMIT)
        return buf.copyOf(len)
    }
}

internal class ProtoField(val id: Int, val wt: Int, val b: ByteArray, val off: Int, val len: Int) {
    val le: Long
        get() {
            var v = 0L
            for (i in len - 1 downTo 0) v = (v shl 8) or (b[off + i].toLong() and 0xFF)
            return v
        }

    fun expect(wt: Int, unseen: Boolean) {
        if (this.wt != wt) fail(ProtoStatus.ERR_FORMAT)
        if (!unseen) fail(ProtoStatus.ERR_DUPLICATE)
    }

    fun expectItem(wt: Int, count: Int, max: Int) {
        if (this.wt != wt) fail(ProtoStatus.ERR_FORMAT)
        if (count >= max) fail(ProtoStatus.ERR_LIMIT)
    }

    fun bool(): Boolean {
        val v = b[off].toInt() and 0xFF
        if (v > 1) fail(ProtoStatus.ERR_FORMAT)
        return v == 1
    }

    fun blob(min: Int, max: Int): Bytes {
        if (len > max) fail(ProtoStatus.ERR_LIMIT)
        if (len < min) fail(ProtoStatus.ERR_FORMAT)
        return Bytes(b.copyOfRange(off, off + len))
    }

    fun array(n: Int): Bytes {
        if (len != n) fail(ProtoStatus.ERR_FORMAT)
        return Bytes(b.copyOfRange(off, off + len))
    }

    fun str(max: Int): String {
        if (len > max) fail(ProtoStatus.ERR_LIMIT)
        return try {
            Charsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
                .decode(ByteBuffer.wrap(b, off, len))
                .toString()
        } catch (e: CharacterCodingException) {
            fail(ProtoStatus.ERR_UTF8)
        }
    }
}

internal class ProtoReader(private val b: ByteArray, private var pos: Int, private val end: Int) {
    val more: Boolean get() = pos < end

    private fun le(at: Int, n: Int): Long {
        var v = 0L
        for (i in n - 1 downTo 0) v = (v shl 8) or (b[at + i].toLong() and 0xFF)
        return v
    }

    fun next(): ProtoField {
        if (end - pos < 2) fail(ProtoStatus.ERR_TRUNCATED)
        val key = le(pos, 2).toInt()
        pos += 2
        val id = key ushr 3
        val wt = key and 7
        if (id == 0 || wt > 4) fail(ProtoStatus.ERR_FORMAT)
        val n: Long
        if (wt == 4) {
            if (end - pos < 4) fail(ProtoStatus.ERR_TRUNCATED)
            n = le(pos, 4)
            pos += 4
        } else {
            n = WIDTH[wt].toLong()
        }
        if ((end - pos).toLong() < n) fail(ProtoStatus.ERR_TRUNCATED)
        val field = ProtoField(id, wt, b, pos, n.toInt())
        pos += n.toInt()
        return field
    }
}

private fun preamble(b: ByteArray): Int {
    if (b.size > MAX_MESSAGE_LEN) fail(ProtoStatus.ERR_LIMIT)
    if (b.size < 2) fail(ProtoStatus.ERR_TRUNCATED)
    if (b[0].toInt() != WIRE_VERSION) fail(ProtoStatus.ERR_VERSION)
    return b[1].toInt() and 0xFF
}
"""


def kt_enc(sch, f, expr, o, ind):
    w = lambda s: o.append(ind + s)
    if f.cat == "int":
        val = f"{expr}.toLong() and 0xFFFFFFFFL" if f.type == "i32" else f"{expr}.toLong()"
        w(f"w.fixed({f.id}, {f.wt}, {val})")
    elif f.cat == "enum":
        w(f"w.fixed({f.id}, 0, {expr}.raw.toLong())")
    elif f.cat == "bool":
        w(f"w.bool({f.id}, {expr})")
    elif f.cat == "str":
        w(f"w.str({f.id}, {expr}, {f.max_len})")
    elif f.cat == "bytes":
        w(f"w.blob({f.id}, {expr}, {f.min_len}, {f.max_len})")
    elif f.cat == "fixed":
        w(f"w.array({f.id}, {expr}, {f.n})")
    else:
        w(f"w.end(w.begin({f.id}).also {{ enc{f.type}(w, {expr}) }})")


def kt_dec(sch, f):
    if f.cat == "int":
        return {"u8": "f.le.toInt().toUByte()", "u16": "f.le.toInt().toUShort()", "u32": "f.le.toUInt()",
                "i32": "f.le.toInt()", "u64": "f.le.toULong()"}[f.type]
    if f.cat == "enum":
        if sch.closed(f.type):
            return f"{f.type}.of(f.le.toInt().toUByte()) ?: fail(ProtoStatus.ERR_FORMAT)"
        return f"{f.type}(f.le.toInt().toUByte())"
    if f.cat == "bool":
        return "f.bool()"
    if f.cat == "str":
        return f"f.str({f.max_len})"
    if f.cat == "bytes":
        return f"f.blob({f.min_len}, {f.max_len})"
    if f.cat == "fixed":
        return f"f.array({f.n})"
    return f"dec{f.type}(f.b, f.off, f.off + f.len)"


def kotlin_source(sch):
    o = []
    w = o.append
    w("// Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit.")
    w("// Borg Protocol v2 codec for Android/JVM: sealed interfaces, data classes, binary codec.")
    w("@file:Suppress(\"unused\", \"MemberVisibilityCanBePrivate\")")
    w("")
    w("package borg.proto")
    w("")
    w("import java.nio.ByteBuffer")
    w("import java.nio.CharBuffer")
    w("import java.nio.charset.CharacterCodingException")
    w("import java.nio.charset.CodingErrorAction")
    w("")
    w(f"const val WIRE_VERSION: Int = {sch.wire_version}")
    w(f"const val MAX_MESSAGE_LEN: Int = {sch.max_message_len}")
    w(f"const val BULK_MAX_MESSAGE_LEN: Int = {sch.bulk_max}")
    w("")
    w("enum class ProtoStatus(val code: Int) {")
    w("    " + ", ".join(f"{n}({v})" for n, v in sch.status) + ",")
    w("}")
    for name, e in sch.enums.items():
        w("")
        if e.get("closed"):
            w(f"enum class {name}(val raw: UByte) {{")
            w("    " + ", ".join(f"{vn}({vv}u)" for vn, vv in e["values"]) + ";")
            w("")
            w("    companion object {")
            w(f"        fun of(raw: UByte): {name}? = entries.firstOrNull {{ it.raw == raw }}")
            w("    }")
            w("}")
            continue
        w("/** Open enum: values unknown to this build are kept in raw. */")
        w("@JvmInline")
        w(f"value class {name}(val raw: UByte) {{")
        w("    companion object {")
        for vn, vv in e["values"]:
            w(f"        val {vn} = {name}({vv}u)")
        w("    }")
        w("}")
    w("")
    w("object MsgKind {")
    for m in sch.messages:
        w(f"    const val {snake(m['type']).upper()}: Int = 0x{m['kind']:02X}")
    w("}")
    w("")
    w("sealed interface Message {")
    w("    val msgKind: Int")
    w("}")
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            w(f"sealed interface {n} {{")
            for v in sch.unions[n]["variants"]:
                w(f"    data class {v['name']}(val value: borg.proto.{v['type']}) : {n}")
            w(f"    data class Unknown(val tag: Int, val raw: Bytes) : {n}")
            w("}")
            continue
        m = sch.by_type.get(n)
        params = []
        for f in sch.structs[n]:
            t = kt_type(sch, f)
            dflt = "? = null" if f.optional else (" = emptyList()" if f.list else "")
            params.append(f"    val {camel(f.name)}: {t}{dflt},")
        w(f"data class {n}(")
        o.extend(params)
        if m:
            w(") : Message {")
            w(f"    override val msgKind: Int get() = MsgKind.{snake(n).upper()}")
            w("}")
        else:
            w(")")
    o.extend(KT_RUNTIME.rstrip("\n").split("\n"))
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            vs = sch.unions[n]["variants"]
            w(f"internal fun enc{n}(w: ProtoWriter, v: {n}) {{")
            w("    when (v) {")
            for var in vs:
                w(f"        is {n}.{var['name']} -> w.end(w.begin({var['tag']}).also {{ enc{var['type']}(w, v.value) }})")
            tags = ", ".join(str(var["tag"]) for var in vs)
            w(f"        is {n}.Unknown -> {{")
            w(f"            if (v.tag < 1 || v.tag > {MAX_FIELD_ID} || v.tag in intArrayOf({tags})) fail(ProtoStatus.ERR_ARG)")
            w("            w.bytes(v.tag, v.raw)")
            w("        }")
            w("    }")
            w("}")
            w("")
            w(f"internal fun dec{n}(b: ByteArray, off: Int, end: Int): {n} {{")
            w("    val r = ProtoReader(b, off, end)")
            w("    val f = r.next()")
            w("    if (f.wt != 4 || r.more) fail(ProtoStatus.ERR_FORMAT)")
            w("    return when (f.id) {")
            for var in vs:
                w(f"        {var['tag']} -> {n}.{var['name']}(dec{var['type']}(f.b, f.off, f.off + f.len))")
            w(f"        else -> {n}.Unknown(f.id, Bytes(f.b.copyOfRange(f.off, f.off + f.len)))")
            w("    }")
            w("}")
            continue
        fields = sch.structs[n]
        w(f"internal fun enc{n}(w: ProtoWriter, v: {n}) {{")
        for f in fields:
            x = f"v.{camel(f.name)}"
            if f.list:
                w(f"    if ({x}.size > {f.max_count}) fail(ProtoStatus.ERR_LIMIT)")
                w(f"    for (x in {x}) {{")
                kt_enc(sch, f, "x", o, "        ")
                w("    }")
            elif f.optional:
                w(f"    {x}?.let {{ x ->")
                kt_enc(sch, f, "x", o, "        ")
                w("    }")
            else:
                kt_enc(sch, f, x, o, "    ")
        w("}")
        w("")
        w(f"internal fun dec{n}(b: ByteArray, off: Int, end: Int): {n} {{")
        w("    val r = ProtoReader(b, off, end)")
        for f in fields:
            if f.list:
                w(f"    val f{f.id} = ArrayList<{kt_type(sch, f, True)}>()")
            else:
                w(f"    var f{f.id}: {kt_type(sch, f)}? = null")
        w("    while (r.more) {")
        w("        val f = r.next()")
        w("        when (f.id) {")
        for f in fields:
            w(f"            {f.id} -> {{")
            if f.list:
                w(f"                f.expectItem({f.wt}, f{f.id}.size, {f.max_count})")
                w(f"                f{f.id}.add({kt_dec(sch, f)})")
            else:
                w(f"                f.expect({f.wt}, f{f.id} == null)")
                w(f"                f{f.id} = {kt_dec(sch, f)}")
            w("            }")
        w("        }")
        w("    }")
        req = [f for f in fields if f.required]
        if req:
            w(f"    if ({' || '.join(f'f{f.id} == null' for f in req)}) fail(ProtoStatus.ERR_MISSING)")
        args = ", ".join(f"{camel(f.name)} = f{f.id}" for f in fields)
        w(f"    return {n}({args})")
        w("}")
    w("")
    w("object BorgProto {")
    w("    /** Mandatory QoS lane of a MsgKind, null for unknown kinds. */")
    w("    fun laneOf(kind: Int): Lane? = when (kind) {")
    for lane in sch.lanes:
        ks = [m for m in sch.messages if m["lane"] == lane]
        w(f"        {', '.join('0x%02X' % m['kind'] for m in ks)} -> Lane.{lane}")
    w("        else -> null")
    w("    }")
    w("")
    w("    /** Frame invariant: known kind, its mandatory lane and the lane's payload cap. */")
    w("    fun checkFrame(kind: Int, lane: Int, payloadLen: Int): ProtoStatus {")
    w("        val want = laneOf(kind) ?: return ProtoStatus.ERR_KIND")
    w("        if (lane != want.raw.toInt()) return ProtoStatus.ERR_LANE")
    w("        if (payloadLen > (if (lane == 3) BULK_MAX_MESSAGE_LEN else MAX_MESSAGE_LEN)) return ProtoStatus.ERR_LIMIT")
    w("        return ProtoStatus.OK")
    w("    }")
    w("")
    w("    /** Validates length, wire version and kind; returns the MsgKind. */")
    w("    fun peek(b: ByteArray): Int {")
    w("        val kind = preamble(b)")
    w("        if (laneOf(kind) == null) fail(ProtoStatus.ERR_KIND)")
    w("        return kind")
    w("    }")
    w("")
    w("    fun encode(m: Message): ByteArray {")
    w("        val w = ProtoWriter(m.msgKind)")
    w("        when (m) {")
    for m in sch.messages:
        w(f"            is {m['type']} -> enc{m['type']}(w, m)")
    w("        }")
    w("        return w.finish()")
    w("    }")
    w("")
    w("    fun decode(b: ByteArray): Message = when (peek(b)) {")
    for m in sch.messages:
        w(f"        0x{m['kind']:02X} -> dec{m['type']}(b, 2, b.size)")
    w("        else -> fail(ProtoStatus.ERR_KIND)")
    w("    }")
    w("")
    w("    /** Decodes a payload that must be of type T (ERR_KIND otherwise). */")
    w("    inline fun <reified T : Message> decodeAs(b: ByteArray): T = decode(b) as? T")
    w("        ?: throw ProtoException(ProtoStatus.ERR_KIND)")
    w("}")
    return "\n".join(o) + "\n"


# ------------------------------------------------------------------ Grail 0.4.0

GRL_SCALAR = {"u8": "u8", "u16": "u16", "u32": "u32", "i32": "i32", "u64": "u64", "bool": "bool", "str": "string",
              "bytes": "u8[]"}
# Fields carried as nominal zero-cost ids (`pub distinct X = u64;`).
GRL_DISTINCT = {"block_id": "BlockId", "turn_id": "TurnId"}


def grl_elem(sch, f):
    if f.cat == "int" and f.name in GRL_DISTINCT:
        return GRL_DISTINCT[f.name]
    if f.cat == "enum":
        return f.type if sch.closed(f.type) else "u8"
    if f.cat == "fixed":
        return f"[{f.n}]u8"
    if f.cat in ("struct", "union"):
        return f.type
    return GRL_SCALAR[f.type]


def grl_type(sch, f):
    t = grl_elem(sch, f)
    if f.list:
        return f"({t})[]" if t.startswith("[") else f"{t}[]"
    return f"{t}?" if f.optional else t


GRL_RUNTIME = r"""
const WIDTH: [4]u64 = [1, 2, 4, 8];

// Growable encoder buffer; every message starts with the wire version and its MsgKind.
pub struct Writer {
    pub buf: u8[]
}

impl Writer {
    pub fn new(kind: u8) -> Writer {
        mut w := Writer { buf: u8[] };
        w.buf.push(WIRE_VERSION);
        w.buf.push(kind);
        return w;
    }

    fn le(&mut self, v: u64, n: u64) {
        mut i: u64 = 0;
        while i < n {
            self.buf.push((v >> (i * 8)).wrap_u8());
            i += 1;
        }
    }

    fn key(&mut self, id: u64, wt: u64) {
        self.le((id << 3) | wt, 2);
    }

    fn fixed(&mut self, id: u64, wt: u64, v: u64) {
        self.key(id, wt);
        self.le(v, WIDTH[wt]);
    }

    fn flag(&mut self, id: u64, v: bool) {
        mut b: u64 = 0;
        if v {
            b = 1;
        }
        self.fixed(id, 0, b);
    }

    fn bytes<a>(&mut self, id: u64, b: &a [u8]) {
        self.key(id, 4);
        self.le(b.len(), 4);
        self.buf.append(b);
    }

    fn text<a>(&mut self, id: u64, s: &a str, max: u64) -> ProtoError!u64 {
        if s.bytes().len() > max {
            return ProtoError::Limit;
        }
        self.bytes(id, s.bytes());
        return self.buf.len();
    }

    fn blob<a>(&mut self, id: u64, b: &a [u8], min: u64, max: u64) -> ProtoError!u64 {
        if b.len() > max {
            return ProtoError::Limit;
        }
        if b.len() < min {
            return ProtoError::Format;
        }
        self.bytes(id, b);
        return self.buf.len();
    }

    fn begin(&mut self, id: u64) -> u64 {
        self.key(id, 4);
        at := self.buf.len();
        self.le(0, 4);
        return at;
    }

    fn end(&mut self, at: u64) {
        n := self.buf.len() - at - 4;
        mut i: u64 = 0;
        while i < 4 {
            self.buf[at + i] = (n >> (i * 8)).wrap_u8();
            i += 1;
        }
    }

    fn finish(self) -> ProtoError!u8[] {
        if self.buf.len() > MAX_MESSAGE_LEN {
            return ProtoError::Limit;
        }
        return self.buf;
    }
}

struct Field<a> {
    id: u64,
    wt: u64,
    data: &a [u8]
}

fn le<a>(d: &a [u8], at: u64, n: u64) -> u64 {
    mut v: u64 = 0;
    mut i := n;
    while i > 0 {
        i -= 1;
        v = (v << 8) | d[at + i].u64();
    }
    return v;
}

fn next_field<a>(d: &a [u8], pos: &mut u64) -> ProtoError!Field<a> {
    if d.len() - pos.* < 2 {
        return ProtoError::Truncated;
    }
    key := le(d, pos.*, 2);
    pos.* += 2;
    id := key >> 3;
    wt := key & 7;
    if id == 0 || wt > 4 {
        return ProtoError::Format;
    }
    mut n: u64 = 0;
    if wt == 4 {
        if d.len() - pos.* < 4 {
            return ProtoError::Truncated;
        }
        n = le(d, pos.*, 4);
        pos.* += 4;
    } else {
        n = WIDTH[wt];
    }
    if d.len() - pos.* < n {
        return ProtoError::Truncated;
    }
    start := pos.*;
    pos.* += n;
    return Field { id: id, wt: wt, data: d[start..start + n] };
}

// Wire type check, then duplicate check; returns the updated presence mask.
fn mark(wt: u64, want: u64, seen: u64, id: u64) -> ProtoError!u64 {
    if wt != want {
        return ProtoError::Format;
    }
    bit := 1 << id;
    if (seen & bit) != 0 {
        return ProtoError::Duplicate;
    }
    return seen | bit;
}

// Wire type check, then list bound; returns the count after this item.
fn mark_item(wt: u64, want: u64, count: u64, max: u64) -> ProtoError!u64 {
    if wt != want {
        return ProtoError::Format;
    }
    if count >= max {
        return ProtoError::Limit;
    }
    return count + 1;
}

fn take_bool<a>(d: &a [u8]) -> ProtoError!bool {
    if d[0] > 1 {
        return ProtoError::Format;
    }
    return d[0] == 1;
}

fn take_str<a>(d: &a [u8], max: u64) -> ProtoError!string {
    if d.len() > max {
        return ProtoError::Limit;
    }
    s := d.to_string() ?? return ProtoError::Utf8;
    return s;
}

fn take_bytes<a>(d: &a [u8], min: u64, max: u64) -> ProtoError!u8[] {
    if d.len() > max {
        return ProtoError::Limit;
    }
    if d.len() < min {
        return ProtoError::Format;
    }
    return d.copy();
}

fn preamble<a>(d: &a [u8]) -> ProtoError!u8 {
    if d.len() > MAX_MESSAGE_LEN {
        return ProtoError::Limit;
    }
    if d.len() < 2 {
        return ProtoError::Truncated;
    }
    if d[0] != WIRE_VERSION {
        return ProtoError::Version;
    }
    return d[1];
}
"""


def grl_fixed_takers(sch):
    sizes = sorted({f.n for fs in sch.structs.values() for f in fs if f.cat == "fixed"})
    o = []
    for n in sizes:
        o += ["", f"fn take_{n}<a>(d: &a [u8]) -> ProtoError![{n}]u8 {{",
              f"    if d.len() != {n} {{", "        return ProtoError::Format;", "    }",
              f"    mut out: [{n}]u8 = [0; {n}];", "    for i, x in d {", "        out[i] = x;", "    }",
              "    return out;", "}"]
    return o


def grl_enc(sch, f, expr, o, ind, ref=False):
    """Encodes `expr`; `ref` marks a borrowed element (`if let Some(x) = &...`, list items)."""
    w = lambda s: o.append(ind + s)
    borrow = "" if ref else "&"
    if f.cat == "int":
        if f.type == "i32":
            val = f"{expr}.wrap_u32().u64()"
        else:
            val = f"{expr}.u64()"
        w(f"w.fixed({f.id}, {f.wt}, {val});")
    elif f.cat == "enum":
        w(f"w.fixed({f.id}, 0, {expr}.u8().u64());" if sch.closed(f.type) else f"w.fixed({f.id}, 0, {expr}.u64());")
    elif f.cat == "bool":
        w(f"w.flag({f.id}, {expr}.*);" if ref else f"w.flag({f.id}, {expr});")
    elif f.cat == "str":
        w(f"w.text({f.id}, {borrow}{expr}, {f.max_len})?;")
    elif f.cat == "bytes":
        w(f"w.blob({f.id}, &{expr}[0..], {f.min_len}, {f.max_len})?;")
    elif f.cat == "fixed":
        w(f"w.bytes({f.id}, &{expr}[0..]);")
    else:
        w(f"at{f.id} := w.begin({f.id});")
        w(f"enc_{snake(f.type)}(w, {borrow}{expr})?;")
        w(f"w.end(at{f.id});")


def grl_dec(sch, f):
    if f.cat == "int":
        if f.name in GRL_DISTINCT:
            return f"{GRL_DISTINCT[f.name]}(le(fl.data, 0, 8))"
        return {"u8": "fl.data[0]", "u16": "le(fl.data, 0, 2).u16()", "u32": "le(fl.data, 0, 4).u32()",
                "i32": "le(fl.data, 0, 4).wrap_i32()", "u64": "le(fl.data, 0, 8)"}[f.type]
    if f.cat == "enum":
        if sch.closed(f.type):
            return f"{snake(f.type)}_from_u8(fl.data[0]) ?? return ProtoError::Format"
        return "fl.data[0]"
    if f.cat == "bool":
        return "take_bool(fl.data)?"
    if f.cat == "str":
        return f"take_str(fl.data, {f.max_len})?"
    if f.cat == "bytes":
        return f"take_bytes(fl.data, {f.min_len}, {f.max_len})?"
    if f.cat == "fixed":
        return f"take_{f.n}(fl.data)?"
    return f"dec_{snake(f.type)}(fl.data)?"


def grail_source(sch):
    o = []
    w = o.append
    w("// Generated by tools/gen_proto.py from proto/borg_proto_v2.json. Do not edit.")
    w("// Borg Protocol v2 codec in Grail 0.4.0 for the Grail TUI. The frame header mirrors")
    w("// native/borg_crypto/borg_crypto.h; payload decoding follows the normative check order of the schema.")
    w("module borg_proto;")
    w("")
    w(f"pub const WIRE_VERSION: u8 = {sch.wire_version};")
    w(f"pub const MAX_MESSAGE_LEN: u64 = {sch.max_message_len};")
    w(f"pub const BULK_MAX_MESSAGE_LEN: u64 = {sch.bulk_max};")
    w(f"pub const FRAME_HEADER_LEN: u64 = {sch.raw['frame']['header_len']};")
    w("")
    w("// Decoded AEAD frame header (borg_crypto.h BorgFrameHeader, 16 bytes, no padding).")
    w("@c struct FrameHeader {")
    w("    pub seq: u64,")
    w("    pub stream_id: u16,")
    w("    pub payload_len: u16,")
    w("    pub flags: u8,")
    w("    pub lane: u8,")
    w("    pub kind: u8,")
    w("    pub version: u8")
    w("}")
    w("")
    w("// Failure statuses; `code()` is the status number shared with the C, TypeScript, Swift and")
    w("// Kotlin codecs.")
    errs = [(pascal(n[4:]), -v) for n, v in sch.status if v < 0]
    w("pub enum ProtoError: u8 {")
    w(",\n".join(f"    {n} = {v}" for n, v in errs))
    w("}")
    w("")
    w("impl ProtoError {")
    w("    pub fn code(self) -> i32 {")
    w("        return 0 - self.u8().i32();")
    w("    }")
    w("}")
    w("")
    for d in sorted(set(GRL_DISTINCT.values())):
        w(f"pub distinct {d} = u64;")
    for name, e in sch.enums.items():
        w("")
        if not e.get("closed"):
            w(f"// Open enum: struct fields carry the raw u8 so values from newer daemons survive.")
        w(f"pub enum {name}: u8 {{")
        w(",\n".join(f"    {pascal(vn)} = {vv}" for vn, vv in e["values"]))
        w("}")
        if e.get("closed"):
            w("")
            w(f"fn {snake(name)}_from_u8(v: u8) -> {name}? {{")
            w("    match v {")
            for vn, vv in e["values"]:
                w(f"        {vv} => {{ return Some({name}::{pascal(vn)}); }},")
            w("        _ => { return None; }")
            w("    }")
            w("}")
    w("")
    w("pub enum MsgKind: u8 {")
    w(",\n".join(f"    {m['type']} = {m['kind']}" for m in sch.messages))
    w("}")
    for n in sch.ordered_types():
        w("")
        if n in sch.unions:
            w(f"pub struct Unknown{n} {{")
            w("    pub tag: u16,")
            w("    pub raw: u8[]")
            w("}")
            w("")
            w(f"pub enum {n} {{")
            w(",\n".join([f"    {v['name']}({v['type']})" for v in sch.unions[n]["variants"]] + [f"    Unknown(Unknown{n})"]))
            w("}")
            continue
        w(f"pub struct {n} {{")
        w(",\n".join(f"    pub {f.name}: {grl_type(sch, f)}" for f in sch.structs[n]))
        w("}")
    w("")
    w("pub enum Message {")
    w(",\n".join(f"    {m['type']}({m['type']})" for m in sch.messages))
    w("}")
    o.extend(GRL_RUNTIME.rstrip("\n").split("\n"))
    o.extend(grl_fixed_takers(sch))
    for n in sch.ordered_types():
        w("")
        fn = snake(n)
        if n in sch.unions:
            vs = sch.unions[n]["variants"]
            w(f"fn enc_{fn}(w: &mut Writer, v: &{n}) -> ProtoError!u64 {{")
            w("    match v {")
            for var in vs:
                w(f"        .{var['name']}(x) => {{")
                w(f"            at := w.begin({var['tag']});")
                w(f"            enc_{snake(var['type'])}(w, x)?;")
                w("            w.end(at);")
                w("        },")
            known = " || ".join(f"u.tag == {var['tag']}" for var in vs)
            w("        .Unknown(u) => {")
            w(f"            if u.tag == 0 || u.tag > {MAX_FIELD_ID} || {known} {{")
            w("                return ProtoError::Arg;")
            w("            }")
            w("            w.bytes(u.tag.u64(), &u.raw[0..]);")
            w("        }")
            w("    }")
            w("    return w.buf.len();")
            w("}")
            w("")
            w(f"fn dec_{fn}<a>(d: &a [u8]) -> ProtoError!{n} {{")
            w("    mut pos: u64 = 0;")
            w("    fl := next_field(d, &mut pos)?;")
            w("    if fl.wt != 4 || pos != d.len() {")
            w("        return ProtoError::Format;")
            w("    }")
            w("    match fl.id {")
            for var in vs:
                w(f"        {var['tag']} => {{ return {n}::{var['name']}(dec_{snake(var['type'])}(fl.data)?); }},")
            w(f"        _ => {{ return {n}::Unknown(Unknown{n} {{ tag: fl.id.u16(), raw: fl.data.copy() }}); }}")
            w("    }")
            w("}")
            continue
        fields = sch.structs[n]
        w(f"fn enc_{fn}(w: &mut Writer, v: &{n}) -> ProtoError!u64 {{")
        for f in fields:
            x = f"v.{f.name}"
            if f.list:
                w(f"    if {x}.len() > {f.max_count} {{")
                w("        return ProtoError::Limit;")
                w("    }")
                w(f"    mut i{f.id}: u64 = 0;")
                w(f"    while i{f.id} < {x}.len() {{")
                w(f"        x := &{x}[i{f.id}];")
                grl_enc(sch, f, "x", o, "        ", ref=True)
                w(f"        i{f.id} += 1;")
                w("    }")
            elif f.optional:
                w(f"    if let Some(x) = &{x} {{")
                grl_enc(sch, f, "x", o, "        ", ref=True)
                w("    }")
            else:
                grl_enc(sch, f, x, o, "    ")
        w("    return w.buf.len();")
        w("}")
        w("")
        w(f"fn dec_{fn}<a>(d: &a [u8]) -> ProtoError!{n} {{")
        w("    mut pos: u64 = 0;")
        w("    mut seen: u64 = 0;")
        for f in fields:
            if f.list:
                w(f"    mut f{f.id}: {grl_type(sch, f)} = [];")
            else:
                w(f"    mut f{f.id}: {grl_elem(sch, f)}? = None;")
        w("    while pos < d.len() {")
        w("        fl := next_field(d, &mut pos)?;")
        w("        match fl.id {")
        for f in fields:
            w(f"            {f.id} => {{")
            if f.list:
                w(f"                mark_item(fl.wt, {f.wt}, f{f.id}.len(), {f.max_count})?;")
                w(f"                f{f.id}.push({grl_dec(sch, f)});")
            else:
                w(f"                seen = mark(fl.wt, {f.wt}, seen, {f.id})?;")
                w(f"                f{f.id} = Some({grl_dec(sch, f)});")
            w("            },")
        w("            _ => {}")
        w("        }")
        w("    }")
        for f in fields:
            if f.required:
                w(f"    let Some(v{f.id}) = f{f.id} else {{")
                w("        return ProtoError::Missing;")
                w("    };")
        args = ", ".join(f"{f.name}: {'v' if f.required else 'f'}{f.id}" for f in fields)
        w(f"    return {n} {{ {args} }};")
        w("}")
    for m in sch.messages:
        fn = snake(m["type"])
        w("")
        w(f"pub fn encode_{fn}(v: &{m['type']}) -> ProtoError!u8[] {{")
        w(f"    mut w := Writer::new(MsgKind::{m['type']}.u8());")
        w(f"    enc_{fn}(&mut w, v)?;")
        w("    return w.finish();")
        w("}")
        w("")
        w(f"pub fn decode_{fn}<a>(d: &a [u8]) -> ProtoError!{m['type']} {{")
        w(f"    if preamble(d)? != MsgKind::{m['type']}.u8() {{")
        w("        return ProtoError::Kind;")
        w("    }")
        w(f"    return dec_{fn}(d[2..]);")
        w("}")
    w("")
    w("// Mandatory lane of a MsgKind, None for kinds this build does not know.")
    w("pub fn lane_of(kind: u8) -> Lane? {")
    w("    match kind {")
    for lane in sch.lanes:
        ks = [m for m in sch.messages if m["lane"] == lane]
        w(f"        {' | '.join(str(m['kind']) for m in ks)} => {{ return Some(Lane::{pascal(lane)}); }},")
    w("        _ => { return None; }")
    w("    }")
    w("}")
    w("")
    w("// Frame invariant: known kind, its mandatory lane and the lane's payload cap.")
    w("pub fn check_frame(h: &FrameHeader) -> ProtoError!u8 {")
    w("    want := lane_of(h.kind) ?? return ProtoError::Kind;")
    w("    if h.lane != want.u8() {")
    w("        return ProtoError::Lane;")
    w("    }")
    w("    mut cap := MAX_MESSAGE_LEN;")
    w("    if h.lane == Lane::L3Bulk.u8() {")
    w("        cap = BULK_MAX_MESSAGE_LEN;")
    w("    }")
    w("    if h.payload_len.u64() > cap {")
    w("        return ProtoError::Limit;")
    w("    }")
    w("    return h.kind;")
    w("}")
    w("")
    w("pub fn decode<a>(d: &a [u8]) -> ProtoError!Message {")
    w("    kind := preamble(d)?;")
    w("    body := d[2..];")
    w("    match kind {")
    for m in sch.messages:
        w(f"        {m['kind']} => {{ return Message::{m['type']}(dec_{snake(m['type'])}(body)?); }},")
    w("        _ => { return ProtoError::Kind; }")
    w("    }")
    w("}")
    w("")
    w("pub fn encode(m: &Message) -> ProtoError!u8[] {")
    w("    match m {")
    for m in sch.messages:
        w(f"        .{m['type']}(v) => {{ return encode_{snake(m['type'])}(v); }}" + ("," if m is not sch.messages[-1] else ""))
    w("    }")
    w("}")
    return "\n".join(o) + "\n"


# ------------------------------------------------------------------ driver

def generate(sch):
    vec = build_vectors(sch)
    return {
        "proto/gen/c/borg_proto.h": c_header(sch),
        "proto/gen/c/borg_proto.c": c_source(sch),
        "proto/gen/c/test_borg_proto.c": c_test(sch, vec),
        "proto/gen/grail/proto.grl": grail_source(sch),
        "proto/gen/ts/borg_proto.ts": ts_source(sch),
        "proto/gen/ts/test_borg_proto.ts": TS_TEST,
        "proto/gen/swift/BorgProto.swift": swift_source(sch),
        "proto/gen/kotlin/BorgProto.kt": kotlin_source(sch),
        "proto/gen/vectors.json": json.dumps(vec, indent=1, ensure_ascii=False) + "\n",
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--check", action="store_true", help="fail if any generated file is missing or stale")
    ap.add_argument("--schema", default=str(SCHEMA_PATH))
    args = ap.parse_args(argv)
    try:
        sch = load_schema(args.schema)
    except SchemaError as e:
        print(f"schema error: {e}", file=sys.stderr)
        return 2
    stale = []
    for rel, text in generate(sch).items():
        path = ROOT / rel
        if args.check:
            if not path.exists() or path.read_text() != text:
                stale.append(rel)
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists() or path.read_text() != text:
            path.write_text(text)
            print(f"wrote {rel}")
    if stale:
        print("stale generated files (run tools/gen_proto.py):\n  " + "\n  ".join(stale), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
