#!/usr/bin/env python3
"""Borg Protocol v2 code generator.

proto/borg_proto_v2.capnp is the only source of truth. Struct layouts (dataWordCount,
pointerCount, slot offsets, discriminants, defaults, annotations) come from the official C++
libcapnp compiler through pycapnp and are snapshotted to proto/schema_layout.json, so codegen and
`--check` also work where pycapnp is not installed. Never edit generated files.

  uv run --with pycapnp python3 tools/gen_capnp.py           # regenerate everything
  uv run --with pycapnp python3 tools/gen_capnp.py --check   # fail if anything is stale
  python3 tools/gen_capnp.py --check                         # same, from the layout snapshot
"""
import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PROTO = ROOT / "proto"
SCHEMA = PROTO / "borg_proto_v2.capnp"
LAYOUT = PROTO / "schema_layout.json"
GEN = PROTO / "gen"

SCALARS = {"bool": 1, "uint8": 8, "uint16": 16, "uint32": 32, "uint64": 64, "int32": 32, "enum": 16}
POINTERS = ("text", "data", "struct", "list")
ANNOTATIONS = ("kind", "lane", "direction", "mutating", "maxLen", "minLen", "fixedLen", "optional",
               "maxCount", "uuidV7", "closed")
# Status codes shared by every target.
STATUS = [("OK", 0), ("ERR_ARG", -1), ("ERR_BUFFER", -2), ("ERR_TRUNCATED", -3), ("ERR_FORMAT", -4),
          ("ERR_UTF8", -5), ("ERR_LIMIT", -6), ("ERR_BOUNDS", -7), ("ERR_TRAVERSAL", -8),
          ("ERR_NESTING", -9), ("ERR_KIND", -10), ("ERR_LANE", -11), ("ERR_PACKED", -12), ("ERR_VALUE", -13)]
ST = dict(STATUS)


class SchemaError(Exception):
    pass


# ---------------------------------------------------------------------------------------------
# Layout extraction (official libcapnp via pycapnp) and snapshot

def _type(t, names):
    k = t.which()
    if k in SCALARS and k != "enum" or k in ("text", "data"):
        return {"kind": k}
    if k == "enum":
        return {"kind": "enum", "name": names[t.enum.typeId]}
    if k == "struct":
        return {"kind": "struct", "name": names[t.struct.typeId]}
    if k == "list":
        return {"kind": "list", "elem": _type(t.list.elementType, names)}
    raise SchemaError(f"unsupported Cap'n Proto type {k}")


def _value(v):
    k = v.which()
    if k in ("void",):
        return None
    if k in ("bool", "uint8", "uint16", "uint32", "uint64", "int32", "enum"):
        return getattr(v, k)
    raise SchemaError(f"unsupported annotation/default value {k}")


def extract_layout():
    """Ask libcapnp for the authoritative layout of every node in the schema."""
    import capnp  # pycapnp, bundling the official C++ libcapnp
    capnp.remove_import_hook()
    mod = capnp.load(str(SCHEMA))
    file_node = mod.schema.node
    nested = [(n.name, n.id) for n in file_node.nestedNodes]
    names = {i: n for n, i in nested}
    ann_ids = {i: n for n, i in nested if n in ANNOTATIONS}
    if set(ann_ids.values()) != set(ANNOTATIONS):
        raise SchemaError("schema must declare every codec annotation")
    out = {"fileId": f"0x{file_node.id:016x}", "consts": {}, "enums": [], "structs": []}

    def anns(node):
        res = {}
        for a in node.annotations:
            if a.id not in ann_ids:
                raise SchemaError(f"unknown annotation {a.id:#x}")
            val = _value(a.value)
            res[ann_ids[a.id]] = True if val is None else val
        return res

    for name, nid in nested:
        if name in ANNOTATIONS:
            continue
        obj = getattr(mod, name)
        if not hasattr(obj, "schema"):
            out["consts"][name] = int(obj)
            continue
        node = obj.schema.node
        kind = node.which()
        if kind == "enum":
            ens = sorted(node.enum.enumerants, key=lambda e: e.codeOrder)
            out["enums"].append({"name": name, "id": f"0x{nid:016x}", **({"closed": True} if anns(node).get("closed") else {}),
                                 "values": [e.name for e in ens]})
            continue
        if kind != "struct":
            raise SchemaError(f"unsupported top-level node {name}: {kind}")
        st = node.struct
        if st.isGroup or node.isGeneric or len(node.nestedNodes):
            raise SchemaError(f"{name}: groups, generics and nested nodes are not supported")
        fields = []
        for f in sorted(st.fields, key=lambda f: f.codeOrder):
            if f.which() != "slot":
                raise SchemaError(f"{name}.{f.name}: groups are not supported")
            slot = f.slot
            ty = _type(slot.type, names)
            dflt = None
            if slot.hadExplicitDefault:
                if ty["kind"] not in SCALARS:
                    raise SchemaError(f"{name}.{f.name}: pointer defaults are not supported")
                dflt = _value(slot.defaultValue)
                if ty["kind"] == "bool":
                    dflt = bool(dflt)
            fd = {"name": f.name, "ordinal": f.ordinal.explicit, "offset": slot.offset, "type": ty}
            if f.discriminantValue != 0xFFFF:
                fd["discriminant"] = f.discriminantValue
            if dflt is not None and dflt != 0:
                fd["default"] = dflt
            a = anns(f)
            if a:
                fd["annotations"] = a
            fields.append(fd)
        sd = {"name": name, "id": f"0x{nid:016x}", "dataWords": st.dataWordCount, "pointers": st.pointerCount}
        if st.discriminantCount:
            sd["discriminantCount"] = st.discriminantCount
            sd["discriminantOffset"] = st.discriminantOffset
        a = anns(node)
        if a:
            sd["annotations"] = a
        sd["fields"] = fields
        out["structs"].append(sd)
    return out


def dump_layout(layout):
    return json.dumps(layout, indent=1, sort_keys=False) + "\n"


def have_capnp():
    try:
        import capnp  # noqa: F401
        return True
    except ImportError:
        return False


# ---------------------------------------------------------------------------------------------
# Model

def snake(name):
    return re.sub(r"(?<=[a-z0-9])([A-Z])", r"_\1", re.sub(r"(?<=[A-Z])([A-Z][a-z])", r"_\1", name)).lower()


def upper(name):
    return snake(name).upper()


def pascal(name):
    return name[:1].upper() + name[1:]


class Field:
    def __init__(self, st, d):
        self.st = st
        self.name = d["name"]
        self.ordinal = d["ordinal"]
        self.offset = d["offset"]
        self.type = d["type"]
        self.kind = d["type"]["kind"]
        self.default = d.get("default", 0)
        self.disc = d.get("discriminant")
        a = d.get("annotations", {})
        self.max_len = a.get("maxLen")
        self.min_len = a.get("minLen", 0)
        self.fixed_len = a.get("fixedLen")
        self.optional = bool(a.get("optional"))
        self.max_count = a.get("maxCount")
        self.uuid_v7 = bool(a.get("uuidV7"))
        self.snake = snake(self.name)
        self.pascal = pascal(self.name)

    @property
    def is_ptr(self):
        return self.kind in POINTERS

    @property
    def elem(self):
        return self.type.get("elem")

    @property
    def bits(self):
        return SCALARS[self.kind]

    @property
    def byte_offset(self):
        return self.offset * self.bits // 8

    @property
    def enum_name(self):
        return self.type.get("name")

    @property
    def struct_name(self):
        if self.kind == "struct":
            return self.type["name"]
        if self.kind == "list" and self.elem["kind"] == "struct":
            return self.elem["name"]
        return None

    @property
    def default_bits(self):
        """Raw XOR mask of the default value as stored on the wire."""
        if self.kind == "bool":
            return 1 if self.default else 0
        if self.kind == "int32":
            return self.default & 0xFFFFFFFF
        return int(self.default)


class Struct:
    def __init__(self, d):
        self.name = d["name"]
        self.id = d["id"]
        self.data_words = d["dataWords"]
        self.pointers = d["pointers"]
        self.disc_count = d.get("discriminantCount", 0)
        self.disc_offset = d.get("discriminantOffset", 0)
        a = d.get("annotations", {})
        self.kind = a.get("kind")
        self.lane = a.get("lane")
        self.direction = a.get("direction")
        self.mutating = bool(a.get("mutating"))
        self.fields = [Field(self, f) for f in d["fields"]]
        self.snake = snake(self.name)
        self.upper = upper(self.name)

    @property
    def union_fields(self):
        return [f for f in self.fields if f.disc is not None]


class Model:
    def __init__(self, layout):
        self.layout = layout
        self.file_id = layout["fileId"]
        self.consts = layout["consts"]
        self.enums = {e["name"]: e for e in layout["enums"]}
        self.structs = {s["name"]: Struct(s) for s in layout["structs"]}
        self.messages = sorted((s for s in self.structs.values() if s.kind is not None), key=lambda s: s.kind)
        self.lanes = self.enums["Lane"]["values"]
        self.direction_values = self.enums["Direction"]["values"]
        self.max_payload = self.consts["maxFramePayload"]
        self.bulk_max = self.consts["bulkLaneMaxPayload"]
        self.traversal = self.consts["traversalLimitWords"]
        self.nesting = self.consts["nestingLimit"]
        self.version = self.consts["protoVersion"]
        self.validate()

    def lane_name(self, s):
        return self.lanes[s.lane]

    def validate(self):
        seen = set()
        for m in self.messages:
            if m.kind in seen:
                raise SchemaError(f"duplicate kind {m.kind}")
            seen.add(m.kind)
            if m.lane is None or m.direction is None:
                raise SchemaError(f"{m.name}: $kind requires $lane and $direction")
            if m.mutating:
                f = m.fields[0] if m.fields else None
                if not (f and f.name == "clientCmdId" and f.ordinal == 0 and f.kind == "data"
                        and f.fixed_len == 16 and f.uuid_v7 and not f.optional):
                    raise SchemaError(f"{m.name}: mutating command needs clientCmdId @0 :Data $fixedLen(16) $uuidV7")
            if self.lanes[m.lane] == "l3Bulk":
                if self.max_encoded_words(m) * 8 + 8 > self.bulk_max:
                    raise SchemaError(f"{m.name}: largest encoding exceeds lane cap {self.bulk_max}")
        for s in self.structs.values():
            for f in s.fields:
                if f.kind == "list" and f.elem["kind"] not in ("struct", "data", "text"):
                    raise SchemaError(f"{s.name}.{f.name}: only List(struct/Data/Text) is supported")
                if f.kind == "list" and f.max_count is None:
                    raise SchemaError(f"{s.name}.{f.name}: lists need $maxCount")
                if f.kind in ("text", "data") and f.max_len is None and f.fixed_len is None:
                    raise SchemaError(f"{s.name}.{f.name}: Text/Data need $maxLen or $fixedLen")
                if f.kind == "struct" and self.structs[f.struct_name].disc_count and f.disc is not None:
                    raise SchemaError("unions of unions are not supported")

    def max_encoded_words(self, s, depth=0):
        if depth > 8:
            raise SchemaError("schema nesting too deep")
        words = 1 + s.data_words + s.pointers
        for f in s.fields:
            words += self.max_ptr_words(f, depth)
        return words

    def max_ptr_words(self, f, depth):
        def blob(n, text):
            return (n + (1 if text else 0) + 7) // 8
        n = f.fixed_len or f.max_len or 0
        if f.kind == "text":
            return blob(n, True)
        if f.kind == "data":
            return blob(n, False)
        if f.kind == "struct":
            return self.max_encoded_words(self.structs[f.struct_name], depth + 1) - 1
        if f.kind == "list":
            e = f.elem
            if e["kind"] == "struct":
                return 1 + f.max_count * (self.max_encoded_words(self.structs[e["name"]], depth + 1) - 1)
            return f.max_count * (1 + blob(n, e["kind"] == "text"))
        return 0


def load_model():
    if have_capnp():
        layout = extract_layout()
    else:
        layout = json.loads(LAYOUT.read_text())
    return Model(layout)


# ---------------------------------------------------------------------------------------------
# Deterministic sample messages: used by the generated C/TS test harnesses and by
# proto/test_proto.py to cross-check every codec against libcapnp.

def _seed(*parts):
    return int.from_bytes(hashlib.sha256("/".join(map(str, parts)).encode()).digest()[:4], "little")


def _utf8_prefix(s, limit):
    b = s.encode()[:limit]
    while True:
        try:
            return b.decode()
        except UnicodeDecodeError:
            b = b[:-1]


def _sample_blob(f, seed, n=None):
    if n is None:
        n = f.fixed_len or max(f.min_len, min(f.max_len, 5 + seed % 23))
    b = bytearray((seed + 37 * i) % 256 for i in range(n))
    if f.uuid_v7:
        b[6] = 0x70 | (b[6] & 0x0F)
        b[8] = 0x80 | (b[8] & 0x3F)
    return bytes(b)


def _sample_text(f, seed):
    return _utf8_prefix(f"{f.name} \u00fc\u2713\U0001F680 #{seed % 1000}\n\"q\"\\", f.max_len)


def sample_struct(model, st, path, variant=None):
    val = {}
    union = st.union_fields
    if union:
        f = union[variant if variant is not None else _seed(path) % len(union)]
        val[f.name] = sample_field(model, f, path + "/" + f.name)
    for f in st.fields:
        if f.disc is not None:
            continue
        seed = _seed(path, f.name)
        if f.optional and seed % 3 == 0:
            continue
        v = sample_field(model, f, path + "/" + f.name)
        if v is not None:
            val[f.name] = v
    return val


def sample_field(model, f, path):
    seed = _seed(path)
    k = f.kind
    if k == "bool":
        return bool(seed % 2) if not f.name.startswith("has") else True
    if f.default and seed % 2 == 0:
        return f.default
    if k == "uint8":
        return 1 + seed % 254
    if k == "uint16":
        return 1 + seed % 65534
    if k == "uint32":
        return 0x80000000 + seed % 0x7FFFFFFF
    if k == "uint64":
        return 0xF000000000000000 + seed
    if k == "int32":
        return -1 - seed % 0x7FFFFFFF
    if k == "enum":
        n = len(model.enums[f.enum_name]["values"])
        return 1 + seed % (n - 1)
    if k == "text":
        return _sample_text(f, seed)
    if k == "data":
        return _sample_blob(f, seed)
    if k == "struct":
        return sample_struct(model, model.structs[f.struct_name], path)
    if k == "list":
        e = f.elem["kind"]
        n = min(f.max_count, 2 + seed % 2)
        if e == "struct":
            return [sample_struct(model, model.structs[f.elem["name"]], f"{path}/{i}") for i in range(n)]
        if e == "data":
            return [_sample_blob(f, _seed(path, i)) for i in range(n)]
        return [_sample_text(f, _seed(path, i)) for i in range(n)]
    raise SchemaError(k)


def samples(model):
    """One vector per message plus every RenderBlock variant carried by RenderBlockCommit."""
    out = []
    for m in model.messages:
        out.append({"name": m.name, "kind": m.kind, "struct": m.name, "value": sample_struct(model, m, m.name)})
    rb = model.structs["RenderBlock"]
    commit = model.structs["RenderBlockCommit"]
    for i, f in enumerate(rb.union_fields):
        val = sample_struct(model, commit, f"RenderBlockCommit/{f.name}")
        val["block"] = sample_struct(model, rb, f"RenderBlockCommit/{f.name}/block", variant=i)
        out.append({"name": f"RenderBlockCommit.{f.name}", "kind": commit.kind, "struct": commit.name, "value": val})
    return out


def expected_json(model, st, val):
    """Canonical JSON form every target's test harness dumps: ordinal order, Data as hex, absent
    pointers as null, union structs as {"which": n, <active member>: ...}."""
    out = {}
    if st.union_fields:
        active = next((f for f in st.union_fields if f.name in val), None)
        out["which"] = active.disc if active else val.get("which", 0)
    for f in st.fields:
        if f.disc is not None and f.name not in val:
            continue
        if f.name not in val:
            out[f.name] = None if f.is_ptr else (bool(f.default) if f.kind == "bool" else f.default)
            continue
        out[f.name] = _json_value(model, f, f.type, val[f.name])
    return out


def _json_value(model, f, ty, v):
    k = ty["kind"]
    if k == "data":
        return v.hex()
    if k == "struct":
        return expected_json(model, model.structs[ty["name"]], v)
    if k == "list":
        return [_json_value(model, f, ty["elem"], x) for x in v]
    return v


def canonical(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":"))

C_H_RT = r'''
#define BORG_PROTO_MAX_SEGMENTS 64u
/* Worst-case packed size of an n-byte unpacked message. */
#define BORG_PROTO_PACK_BOUND(n) ((n) + ((n) / 8u) * 2u + 16u)

typedef struct BorgText { const char *ptr; size_t len; } BorgText;      /* borrowed, not NUL-terminated by len */
typedef struct BorgData { const uint8_t *ptr; size_t len; } BorgData;  /* borrowed */

/* A received message. It borrows the caller's buffer (any alignment) and owns nothing. */
typedef struct BorgMsg {
    const uint8_t *seg[BORG_PROTO_MAX_SEGMENTS];
    uint32_t seg_words[BORG_PROTO_MAX_SEGMENTS];
    uint32_t seg_count;
    uint64_t traversal_limit; /* words; default BORG_PROTO_TRAVERSAL_LIMIT_WORDS */
    uint32_t nesting_limit;   /* default BORG_PROTO_NESTING_LIMIT */
} BorgMsg;

typedef struct BorgStruct {
    const BorgMsg *msg;
    uint32_t seg, data, ptrs; /* word indexes inside segment seg */
    uint16_t data_words, ptr_count;
} BorgStruct;

/* Uniform list view: element i is a struct of (data_words, ptr_count) at start + i * step. A list of
 * pointers is viewed as structs with one pointer each. */
typedef struct BorgList {
    const BorgMsg *msg;
    uint32_t seg, start, count, step;
    uint16_t data_words, ptr_count;
} BorgList;

typedef struct BorgBuilder {
    uint8_t *buf;     /* 8-byte segment table, then one segment */
    size_t cap, used; /* bytes */
    int status;       /* sticky: first error */
    int owned;        /* buf is a heap arena grown by the builder */
} BorgBuilder;

typedef struct BorgStructBuilder {
    BorgBuilder *b;
    uint32_t data, ptrs; /* word indexes in the segment */
    uint16_t data_words, ptr_count;
} BorgStructBuilder;

typedef struct BorgListBuilder {
    BorgBuilder *b;
    uint32_t start, count, step;
    uint16_t data_words, ptr_count;
} BorgListBuilder;

typedef struct BorgFieldDesc {
    uint8_t kind, flags;
    uint16_t disc;     /* union discriminant, 0xffff when not in a union */
    uint32_t slot;     /* pointer index, or 16-bit data offset for enums */
    uint32_t min_len, max_len, fixed_len, max_count, enum_count;
    const struct BorgStructDesc *sub;
} BorgFieldDesc;

typedef struct BorgStructDesc {
    const char *name;
    uint16_t data_words, ptr_count, has_union, disc_offset;
    uint32_t field_count;
    const BorgFieldDesc *fields;
} BorgStructDesc;

typedef struct BorgMessageInfo {
    uint8_t kind, lane, mutating, direction; /* direction: 0 client->daemon, 1 daemon->client */
    const char *name;
    const BorgStructDesc *desc;
} BorgMessageInfo;

/* Frame metadata and checks. */
const BorgMessageInfo *borg_message_info(uint8_t kind); /* NULL for unknown kinds */
int borg_frame_check(uint8_t kind, uint8_t lane, size_t payload_len);
const char *borg_status_name(int status);

/* Reading: parse the segment table (zero-copy), validate against the schema, then read. */
int borg_msg_init(BorgMsg *m, const uint8_t *buf, size_t len);
int borg_msg_validate(BorgMsg *m, const BorgStructDesc *root);
BorgStruct borg_msg_root(const BorgMsg *m);
/* Checks the frame (kind, lane, size), parses and validates. Accessors are then infallible. */
int borg_decode_frame(BorgMsg *m, uint8_t kind, uint8_t lane, const uint8_t *payload, size_t len);
/* Same for a packed payload; unpacks into caller scratch, which m then borrows. */
int borg_decode_frame_packed(BorgMsg *m, uint8_t kind, uint8_t lane, const uint8_t *payload, size_t len,
                             uint8_t *scratch, size_t scratch_cap);

/* Standard Cap'n Proto packing. */
int borg_pack(const uint8_t *in, size_t len, uint8_t *out, size_t cap, size_t *out_len);
int borg_unpack(const uint8_t *in, size_t len, uint8_t *out, size_t cap, size_t *out_len);

/* Low-level accessors used by the generated inline functions. All are bounds-checked and return
 * defaults on malformed input, so they stay memory-safe even on unvalidated messages. */
uint8_t borg_rd_u8(BorgStruct s, uint32_t byte_off);
uint16_t borg_rd_u16(BorgStruct s, uint32_t byte_off);
uint32_t borg_rd_u32(BorgStruct s, uint32_t byte_off);
uint64_t borg_rd_u64(BorgStruct s, uint32_t byte_off);
bool borg_rd_bool(BorgStruct s, uint32_t bit_off);
bool borg_rd_has(BorgStruct s, uint32_t idx);
BorgText borg_rd_text(BorgStruct s, uint32_t idx);
BorgData borg_rd_data(BorgStruct s, uint32_t idx);
BorgStruct borg_rd_struct(BorgStruct s, uint32_t idx);
BorgList borg_rd_list(BorgStruct s, uint32_t idx);
BorgStruct borg_list_elem(BorgList l, uint32_t i);

/* Building into a caller buffer (buf != NULL) or a growable heap arena (buf == NULL). */
void borg_builder_init(BorgBuilder *b, uint8_t *buf, size_t cap);
void borg_builder_free(BorgBuilder *b);
BorgStructBuilder borg_builder_root(BorgBuilder *b, uint16_t data_words, uint16_t ptr_count);
/* Writes the segment table and validates the message as `kind`; out borrows the builder. */
int borg_builder_finish(BorgBuilder *b, uint8_t kind, const uint8_t **out, size_t *out_len);
void borg_wr_u8(BorgStructBuilder s, uint32_t byte_off, uint8_t v);
void borg_wr_u16(BorgStructBuilder s, uint32_t byte_off, uint16_t v);
void borg_wr_u32(BorgStructBuilder s, uint32_t byte_off, uint32_t v);
void borg_wr_u64(BorgStructBuilder s, uint32_t byte_off, uint64_t v);
void borg_wr_bool(BorgStructBuilder s, uint32_t bit_off, bool v);
void borg_wr_text(BorgStructBuilder s, uint32_t idx, const char *p, size_t len);
void borg_wr_data(BorgStructBuilder s, uint32_t idx, const uint8_t *p, size_t len);
BorgStructBuilder borg_wr_struct(BorgStructBuilder s, uint32_t idx, uint16_t data_words, uint16_t ptr_count);
BorgListBuilder borg_wr_struct_list(BorgStructBuilder s, uint32_t idx, uint32_t n, uint16_t data_words, uint16_t ptr_count);
BorgListBuilder borg_wr_ptr_list(BorgStructBuilder s, uint32_t idx, uint32_t n);
BorgStructBuilder borg_list_builder_elem(BorgListBuilder l, uint32_t i);
'''

C_C_RT = r'''
#include <stdlib.h>
#include <string.h>

enum { K_TEXT = 1, K_DATA = 2, K_STRUCT = 3, K_LIST_STRUCT = 4, K_LIST_DATA = 5, K_LIST_TEXT = 6, K_ENUM = 7 };
enum { F_OPTIONAL = 1, F_UUID_V7 = 2 };

static uint64_t ld64(const uint8_t *p) {
    return (uint64_t)p[0] | (uint64_t)p[1] << 8 | (uint64_t)p[2] << 16 | (uint64_t)p[3] << 24 |
           (uint64_t)p[4] << 32 | (uint64_t)p[5] << 40 | (uint64_t)p[6] << 48 | (uint64_t)p[7] << 56;
}
static uint32_t ld32(const uint8_t *p) {
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}
static void st64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static void st32(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i));
}

const char *borg_status_name(int status) {
    switch (status) {
@STATUS_NAMES@
    default: return "ERR_UNKNOWN";
    }
}

/* ---- Pointer resolution ---------------------------------------------------------------------- */

static const BorgStruct EMPTY_STRUCT = {NULL, 0, 0, 0, 0, 0};
static const BorgList EMPTY_LIST = {NULL, 0, 0, 0, 0, 0, 0};

typedef struct Resolved { uint32_t seg; uint64_t ptr; int64_t at; } Resolved;

static uint64_t word(const BorgMsg *m, uint32_t seg, uint64_t idx) { return ld64(m->seg[seg] + idx * 8u); }
static int64_t ptr_offset(uint64_t p) { return (int64_t)((int32_t)(uint32_t)p >> 2); }

/* Resolves the pointer at (seg, idx), following far pointers. at = content word index. */
static int resolve(const BorgMsg *m, uint32_t seg, uint64_t idx, Resolved *r) {
    uint64_t p = word(m, seg, idx);
    if ((p & 3u) != 2u) {
        r->seg = seg; r->ptr = p; r->at = (int64_t)idx + 1 + ptr_offset(p);
        return BORG_PROTO_OK;
    }
    uint32_t sid = (uint32_t)(p >> 32);
    uint64_t pad = (uint32_t)p >> 3;
    if (sid >= m->seg_count) return BORG_PROTO_ERR_BOUNDS;
    if (!(p & 4u)) {
        if (pad + 1 > m->seg_words[sid]) return BORG_PROTO_ERR_BOUNDS;
        uint64_t q = word(m, sid, pad);
        if ((q & 3u) == 2u) return BORG_PROTO_ERR_FORMAT;
        r->seg = sid; r->ptr = q; r->at = (int64_t)pad + 1 + ptr_offset(q);
        return BORG_PROTO_OK;
    }
    if (pad + 2 > m->seg_words[sid]) return BORG_PROTO_ERR_BOUNDS;
    uint64_t land = word(m, sid, pad), tag = word(m, sid, pad + 1);
    if ((land & 7u) != 2u || (tag & 3u) == 2u) return BORG_PROTO_ERR_FORMAT;
    uint32_t sid2 = (uint32_t)(land >> 32);
    if (sid2 >= m->seg_count) return BORG_PROTO_ERR_BOUNDS;
    r->seg = sid2; r->ptr = tag; r->at = (int64_t)((uint32_t)land >> 3);
    return BORG_PROTO_OK;
}

static int in_bounds(const BorgMsg *m, uint32_t seg, int64_t at, uint64_t words) {
    return at >= 0 && (uint64_t)at <= m->seg_words[seg] && words <= m->seg_words[seg] - (uint64_t)at;
}

/* ---- Message framing ------------------------------------------------------------------------- */

int borg_msg_init(BorgMsg *m, const uint8_t *buf, size_t len) {
    if (!m || (!buf && len)) return BORG_PROTO_ERR_ARG;
    memset(m, 0, sizeof *m);
    m->traversal_limit = BORG_PROTO_TRAVERSAL_LIMIT_WORDS;
    m->nesting_limit = BORG_PROTO_NESTING_LIMIT;
    if (len < 8) return BORG_PROTO_ERR_TRUNCATED;
    uint64_t count = (uint64_t)ld32(buf) + 1;
    if (count > BORG_PROTO_MAX_SEGMENTS) return BORG_PROTO_ERR_LIMIT;
    uint64_t header = (4 * (count + 1) + 7) & ~(uint64_t)7;
    if (len < header) return BORG_PROTO_ERR_TRUNCATED;
    uint64_t total = header;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t w = ld32(buf + 4 + 4 * i);
        m->seg_words[i] = w;
        m->seg[i] = buf + total;
        total += (uint64_t)w * 8;
        if (total > len) return BORG_PROTO_ERR_TRUNCATED;
    }
    if (total != len) return BORG_PROTO_ERR_FORMAT;
    if (m->seg_words[0] == 0) return BORG_PROTO_ERR_BOUNDS;
    m->seg_count = (uint32_t)count;
    return BORG_PROTO_OK;
}

/* ---- Validation ------------------------------------------------------------------------------ */

typedef struct Walk { const BorgMsg *m; uint64_t left; } Walk;

static int spend(Walk *w, uint64_t words) {
    if (words > w->left) return BORG_PROTO_ERR_TRAVERSAL;
    w->left -= words;
    return BORG_PROTO_OK;
}

static int utf8_ok(const uint8_t *s, size_t n) {
    size_t i = 0;
    while (i < n) {
        uint8_t c = s[i];
        if (c < 0x80) { i++; continue; }
        size_t k;
        uint32_t cp, min;
        if ((c & 0xE0) == 0xC0) { k = 1; cp = c & 0x1Fu; min = 0x80; }
        else if ((c & 0xF0) == 0xE0) { k = 2; cp = c & 0x0Fu; min = 0x800; }
        else if ((c & 0xF8) == 0xF0) { k = 3; cp = c & 0x07u; min = 0x10000; }
        else return 0;
        if (n - i <= k) return 0;
        for (size_t j = 1; j <= k; j++) {
            if ((s[i + j] & 0xC0) != 0x80) return 0;
            cp = (cp << 6) | (s[i + j] & 0x3Fu);
        }
        if (cp < min || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)) return 0;
        i += k + 1;
    }
    return 1;
}

static int walk_any(Walk *w, uint32_t seg, uint64_t idx, uint32_t depth);

static int walk_ptrs(Walk *w, uint32_t seg, uint64_t at, uint32_t n, uint32_t depth) {
    for (uint32_t i = 0; i < n; i++) {
        int rc = walk_any(w, seg, at + i, depth);
        if (rc) return rc;
    }
    return BORG_PROTO_OK;
}

/* Bounds of a list pointer's content (composite tag excluded). */
typedef struct ListInfo { uint32_t seg; uint64_t at, count, words; uint32_t es; uint16_t dw, pc; } ListInfo;

static int list_info(const BorgMsg *m, const Resolved *r, ListInfo *li) {
    static const uint8_t bits[6] = {0, 1, 8, 16, 32, 64};
    li->seg = r->seg;
    li->es = (uint32_t)(r->ptr >> 32) & 7u;
    li->count = r->ptr >> 35;
    li->dw = 0; li->pc = 0;
    if (li->es == 7) {
        if (!in_bounds(m, r->seg, r->at, li->count + 1)) return BORG_PROTO_ERR_BOUNDS;
        uint64_t tag = word(m, r->seg, (uint64_t)r->at);
        if ((tag & 3u) != 0) return BORG_PROTO_ERR_FORMAT;
        li->words = li->count;
        li->count = (uint32_t)tag >> 2;
        li->dw = (uint16_t)(tag >> 32); li->pc = (uint16_t)(tag >> 48);
        if (li->count * ((uint64_t)li->dw + li->pc) > li->words) return BORG_PROTO_ERR_BOUNDS;
        li->at = (uint64_t)r->at + 1;
        return BORG_PROTO_OK;
    }
    li->words = li->es == 6 ? li->count : (li->count * bits[li->es] + 63) / 64;
    if (li->es == 6) li->pc = 1;
    if (!in_bounds(m, r->seg, r->at, li->words)) return BORG_PROTO_ERR_BOUNDS;
    li->at = (uint64_t)r->at;
    return BORG_PROTO_OK;
}

static int walk_any(Walk *w, uint32_t seg, uint64_t idx, uint32_t depth) {
    const BorgMsg *m = w->m;
    if (word(m, seg, idx) == 0) return BORG_PROTO_OK;
    if (depth >= m->nesting_limit) return BORG_PROTO_ERR_NESTING;
    Resolved r;
    int rc = resolve(m, seg, idx, &r);
    if (rc) return rc;
    uint32_t type = (uint32_t)r.ptr & 3u;
    if (type == 0) {
        uint16_t dw = (uint16_t)(r.ptr >> 32), pc = (uint16_t)(r.ptr >> 48);
        if (!in_bounds(m, r.seg, r.at, (uint64_t)dw + pc)) return BORG_PROTO_ERR_BOUNDS;
        if ((rc = spend(w, (uint64_t)dw + pc))) return rc;
        return walk_ptrs(w, r.seg, (uint64_t)r.at + dw, pc, depth + 1);
    }
    if (type != 1) return BORG_PROTO_ERR_FORMAT;
    ListInfo li;
    if ((rc = list_info(m, &r, &li))) return rc;
    uint64_t per = (uint64_t)li.dw + li.pc;
    if ((rc = spend(w, li.es == 7 ? li.words + 1 + (per ? 0 : li.count) : li.es == 0 ? li.count : li.words))) return rc;
    if (li.es < 6) return BORG_PROTO_OK;
    for (uint64_t i = 0; i < li.count; i++)
        if ((rc = walk_ptrs(w, li.seg, li.at + i * per + li.dw, li.pc, depth + 1))) return rc;
    return BORG_PROTO_OK;
}

static int check_blob(const BorgFieldDesc *f, const uint8_t *p, uint64_t len, int text) {
    if (f->max_len && len > f->max_len) return BORG_PROTO_ERR_LIMIT;
    if (len < f->min_len || (f->fixed_len && len != f->fixed_len)) return BORG_PROTO_ERR_VALUE;
    if ((f->flags & F_UUID_V7) && (len != 16 || (p[6] >> 4) != 7 || (p[8] & 0xC0) != 0x80)) return BORG_PROTO_ERR_VALUE;
    if (text && !utf8_ok(p, (size_t)len)) return BORG_PROTO_ERR_UTF8;
    return BORG_PROTO_OK;
}

static int walk_blob(Walk *w, uint32_t seg, uint64_t idx, const BorgFieldDesc *f, int text, uint32_t depth) {
    const BorgMsg *m = w->m;
    if (word(m, seg, idx) == 0) {
        if (f->flags & F_OPTIONAL) return BORG_PROTO_OK;
        return (f->min_len || f->fixed_len || (f->flags & F_UUID_V7)) ? BORG_PROTO_ERR_VALUE : BORG_PROTO_OK;
    }
    if (depth >= m->nesting_limit) return BORG_PROTO_ERR_NESTING;
    Resolved r;
    int rc = resolve(m, seg, idx, &r);
    if (rc) return rc;
    if ((r.ptr & 3u) != 1u || ((r.ptr >> 32) & 7u) != 2u) return BORG_PROTO_ERR_FORMAT;
    ListInfo li;
    if ((rc = list_info(m, &r, &li))) return rc;
    if ((rc = spend(w, li.words))) return rc;
    const uint8_t *p = m->seg[li.seg] + li.at * 8u;
    uint64_t len = li.count;
    if (text) {
        if (len == 0 || p[len - 1] != 0) return BORG_PROTO_ERR_FORMAT;
        len--;
    }
    return check_blob(f, p, len, text);
}

static int walk_struct_body(Walk *w, uint32_t seg, uint64_t data, uint16_t dw, uint16_t pc,
                            const BorgStructDesc *d, uint32_t depth);

static int walk_struct(Walk *w, uint32_t seg, uint64_t idx, const BorgStructDesc *d, uint32_t depth) {
    const BorgMsg *m = w->m;
    if (word(m, seg, idx) == 0) return walk_struct_body(w, 0, 0, 0, 0, d, depth);
    if (depth >= m->nesting_limit) return BORG_PROTO_ERR_NESTING;
    Resolved r;
    int rc = resolve(m, seg, idx, &r);
    if (rc) return rc;
    if ((r.ptr & 3u) != 0) return BORG_PROTO_ERR_FORMAT;
    uint16_t dw = (uint16_t)(r.ptr >> 32), pc = (uint16_t)(r.ptr >> 48);
    if (!in_bounds(m, r.seg, r.at, (uint64_t)dw + pc)) return BORG_PROTO_ERR_BOUNDS;
    if ((rc = spend(w, (uint64_t)dw + pc))) return rc;
    return walk_struct_body(w, r.seg, (uint64_t)r.at, dw, pc, d, depth + 1);
}

static int walk_list(Walk *w, uint32_t seg, uint64_t idx, const BorgFieldDesc *f, uint32_t depth) {
    const BorgMsg *m = w->m;
    if (word(m, seg, idx) == 0) return BORG_PROTO_OK;
    if (depth >= m->nesting_limit) return BORG_PROTO_ERR_NESTING;
    Resolved r;
    int rc = resolve(m, seg, idx, &r);
    if (rc) return rc;
    if ((r.ptr & 3u) != 1u) return BORG_PROTO_ERR_FORMAT;
    uint32_t es = (uint32_t)(r.ptr >> 32) & 7u;
    if (es != (f->kind == K_LIST_STRUCT ? 7u : 6u)) return BORG_PROTO_ERR_FORMAT;
    ListInfo li;
    if ((rc = list_info(m, &r, &li))) return rc;
    if (li.count > f->max_count) return BORG_PROTO_ERR_LIMIT;
    uint64_t per = (uint64_t)li.dw + li.pc;
    if ((rc = spend(w, es == 7 ? li.words + 1 + (per ? 0 : li.count) : li.words))) return rc;
    for (uint64_t i = 0; i < li.count; i++) {
        uint64_t at = li.at + i * per;
        rc = f->kind == K_LIST_STRUCT ? walk_struct_body(w, li.seg, at, li.dw, li.pc, f->sub, depth + 1)
                                      : walk_blob(w, li.seg, at, f, f->kind == K_LIST_TEXT, depth + 1);
        if (rc) return rc;
    }
    return BORG_PROTO_OK;
}

static int walk_struct_body(Walk *w, uint32_t seg, uint64_t data, uint16_t dw, uint16_t pc,
                            const BorgStructDesc *d, uint32_t depth) {
    const BorgMsg *m = w->m;
    BorgStruct s = {m, seg, (uint32_t)data, (uint32_t)(data + dw), dw, pc};
    uint16_t which = d->has_union ? borg_rd_u16(s, 2u * d->disc_offset) : 0xFFFFu;
    uint64_t claimed = 0; /* pointer slots handled by a known field (descs have < 64 pointers) */
    int rc;
    for (uint32_t i = 0; i < d->field_count; i++) {
        const BorgFieldDesc *f = &d->fields[i];
        if (f->disc != 0xFFFFu && f->disc != which) continue;
        if (f->kind == K_ENUM) {
            if (borg_rd_u16(s, 2u * f->slot) >= f->enum_count) return BORG_PROTO_ERR_VALUE;
            continue;
        }
        if (f->slot >= pc) {
            /* Field absent from an older/smaller struct: validate it as a null pointer. */
            if (f->kind == K_TEXT || f->kind == K_DATA) {
                if (!(f->flags & F_OPTIONAL) && (f->min_len || f->fixed_len || (f->flags & F_UUID_V7)))
                    return BORG_PROTO_ERR_VALUE;
            } else if (f->kind == K_STRUCT) {
                if ((rc = walk_struct_body(w, 0, 0, 0, 0, f->sub, depth))) return rc;
            }
            continue;
        }
        claimed |= (uint64_t)1 << f->slot;
        uint64_t at = data + dw + f->slot;
        switch (f->kind) {
        case K_TEXT: rc = walk_blob(w, seg, at, f, 1, depth); break;
        case K_DATA: rc = walk_blob(w, seg, at, f, 0, depth); break;
        case K_STRUCT: rc = walk_struct(w, seg, at, f->sub, depth); break;
        default: rc = walk_list(w, seg, at, f, depth); break;
        }
        if (rc) return rc;
    }
    for (uint32_t i = 0; i < pc; i++) {
        if (i < 64 && (claimed >> i & 1u)) continue;
        if ((rc = walk_any(w, seg, data + dw + i, depth))) return rc;
    }
    return BORG_PROTO_OK;
}

int borg_msg_validate(BorgMsg *m, const BorgStructDesc *root) {
    if (!m || !root || !m->seg_count) return BORG_PROTO_ERR_ARG;
    Walk w = {m, m->traversal_limit};
    return walk_struct(&w, 0, 0, root, 0);
}

BorgStruct borg_msg_root(const BorgMsg *m) {
    if (!m || !m->seg_count) return EMPTY_STRUCT;
    BorgStruct root = {m, 0, 0, 0, 0, 1};
    return borg_rd_struct(root, 0);
}

/* ---- Frames ---------------------------------------------------------------------------------- */

int borg_frame_check(uint8_t kind, uint8_t lane, size_t payload_len) {
    const BorgMessageInfo *info = borg_message_info(kind);
    if (!info) return BORG_PROTO_ERR_KIND;
    if (lane != info->lane) return BORG_PROTO_ERR_LANE;
    if (payload_len > BORG_PROTO_MAX_FRAME_PAYLOAD) return BORG_PROTO_ERR_LIMIT;
    if (lane == BORG_LANE_L3_BULK && payload_len > BORG_PROTO_BULK_MAX_PAYLOAD) return BORG_PROTO_ERR_LIMIT;
    return BORG_PROTO_OK;
}

int borg_decode_frame(BorgMsg *m, uint8_t kind, uint8_t lane, const uint8_t *payload, size_t len) {
    int rc = borg_frame_check(kind, lane, len);
    if (rc) return rc;
    if ((rc = borg_msg_init(m, payload, len))) return rc;
    return borg_msg_validate(m, borg_message_info(kind)->desc);
}

int borg_decode_frame_packed(BorgMsg *m, uint8_t kind, uint8_t lane, const uint8_t *payload, size_t len,
                             uint8_t *scratch, size_t scratch_cap) {
    int rc = borg_frame_check(kind, lane, len);
    if (rc) return rc;
    size_t n = 0;
    if ((rc = borg_unpack(payload, len, scratch, scratch_cap, &n))) return rc;
    if ((rc = borg_msg_init(m, scratch, n))) return rc;
    return borg_msg_validate(m, borg_message_info(kind)->desc);
}

/* ---- Packing --------------------------------------------------------------------------------- */

int borg_pack(const uint8_t *in, size_t len, uint8_t *out, size_t cap, size_t *out_len) {
    if ((!in && len) || !out_len || (len & 7u)) return BORG_PROTO_ERR_ARG;
    size_t o = 0, i = 0;
#define PUT(v) do { if (o >= cap) return BORG_PROTO_ERR_BUFFER; out[o++] = (uint8_t)(v); } while (0)
    while (i < len) {
        size_t tag_at = o;
        uint8_t tag = 0;
        PUT(0);
        for (int k = 0; k < 8; k++)
            if (in[i + (size_t)k]) { tag |= (uint8_t)(1u << k); PUT(in[i + (size_t)k]); }
        out[tag_at] = tag;
        i += 8;
        if (tag == 0) {
            size_t n = 0;
            while (n < 255 && i < len && ld64(in + i) == 0) { n++; i += 8; }
            PUT(n);
        } else if (tag == 0xFF) {
            size_t start = i, n = 0;
            while (n < 255 && i < len) {
                int zeros = 0;
                for (int k = 0; k < 8; k++) zeros += in[i + (size_t)k] == 0;
                if (zeros >= 2) break;
                n++; i += 8;
            }
            PUT(n);
            if (cap - o < i - start) return BORG_PROTO_ERR_BUFFER;
            memcpy(out + o, in + start, i - start);
            o += i - start;
        }
    }
#undef PUT
    *out_len = o;
    return BORG_PROTO_OK;
}

int borg_unpack(const uint8_t *in, size_t len, uint8_t *out, size_t cap, size_t *out_len) {
    if ((!in && len) || !out_len) return BORG_PROTO_ERR_ARG;
    size_t i = 0, o = 0;
    while (i < len) {
        uint8_t tag = in[i++];
        if (cap - o < 8) return BORG_PROTO_ERR_LIMIT;
        for (int k = 0; k < 8; k++) {
            if (tag >> k & 1u) {
                if (i >= len) return BORG_PROTO_ERR_PACKED;
                out[o++] = in[i++];
            } else {
                out[o++] = 0;
            }
        }
        if (tag == 0 || tag == 0xFF) {
            if (i >= len) return BORG_PROTO_ERR_PACKED;
            size_t n = (size_t)in[i++] * 8u;
            if (cap - o < n) return BORG_PROTO_ERR_LIMIT;
            if (tag == 0) {
                memset(out + o, 0, n);
            } else {
                if (len - i < n) return BORG_PROTO_ERR_PACKED;
                memcpy(out + o, in + i, n);
                i += n;
            }
            o += n;
        }
    }
    *out_len = o;
    return BORG_PROTO_OK;
}

/* ---- Reading --------------------------------------------------------------------------------- */


uint8_t borg_rd_u8(BorgStruct s, uint32_t off) {
    return off + 1u <= 8u * s.data_words ? s.msg->seg[s.seg][8u * s.data + off] : 0;
}
uint16_t borg_rd_u16(BorgStruct s, uint32_t off) {
    if (off + 2u > 8u * s.data_words) return 0;
    const uint8_t *p = s.msg->seg[s.seg] + 8u * s.data + off;
    return (uint16_t)(p[0] | p[1] << 8);
}
uint32_t borg_rd_u32(BorgStruct s, uint32_t off) {
    return off + 4u <= 8u * s.data_words ? ld32(s.msg->seg[s.seg] + 8u * s.data + off) : 0;
}
uint64_t borg_rd_u64(BorgStruct s, uint32_t off) {
    return off + 8u <= 8u * s.data_words ? ld64(s.msg->seg[s.seg] + 8u * s.data + off) : 0;
}
bool borg_rd_bool(BorgStruct s, uint32_t bit) {
    return (borg_rd_u8(s, bit / 8u) >> (bit % 8u)) & 1u;
}
bool borg_rd_has(BorgStruct s, uint32_t idx) {
    return idx < s.ptr_count && word(s.msg, s.seg, (uint64_t)s.ptrs + idx) != 0;
}

static int rd_list_ptr(BorgStruct s, uint32_t idx, ListInfo *li) {
    if (!borg_rd_has(s, idx)) return 0;
    Resolved r;
    if (resolve(s.msg, s.seg, (uint64_t)s.ptrs + idx, &r) || (r.ptr & 3u) != 1u) return 0;
    return list_info(s.msg, &r, li) == BORG_PROTO_OK;
}

BorgData borg_rd_data(BorgStruct s, uint32_t idx) {
    ListInfo li;
    BorgData d = {NULL, 0};
    if (!rd_list_ptr(s, idx, &li) || li.es != 2) return d;
    d.ptr = s.msg->seg[li.seg] + li.at * 8u;
    d.len = (size_t)li.count;
    return d;
}
BorgText borg_rd_text(BorgStruct s, uint32_t idx) {
    BorgData d = borg_rd_data(s, idx);
    BorgText t = {"", 0};
    if (d.len && d.ptr[d.len - 1] == 0) { t.ptr = (const char *)d.ptr; t.len = d.len - 1; }
    return t;
}
BorgStruct borg_rd_struct(BorgStruct s, uint32_t idx) {
    if (!borg_rd_has(s, idx)) return EMPTY_STRUCT;
    Resolved r;
    if (resolve(s.msg, s.seg, (uint64_t)s.ptrs + idx, &r) || (r.ptr & 3u) != 0) return EMPTY_STRUCT;
    uint16_t dw = (uint16_t)(r.ptr >> 32), pc = (uint16_t)(r.ptr >> 48);
    if (!in_bounds(s.msg, r.seg, r.at, (uint64_t)dw + pc)) return EMPTY_STRUCT;
    BorgStruct out = {s.msg, r.seg, (uint32_t)r.at, (uint32_t)r.at + dw, dw, pc};
    return out;
}
BorgList borg_rd_list(BorgStruct s, uint32_t idx) {
    ListInfo li;
    if (!rd_list_ptr(s, idx, &li) || (li.es != 6 && li.es != 7)) return EMPTY_LIST;
    BorgList l = {s.msg, li.seg, (uint32_t)li.at, (uint32_t)li.count, (uint32_t)(li.dw + li.pc), li.dw, li.pc};
    return l;
}
BorgStruct borg_list_elem(BorgList l, uint32_t i) {
    if (i >= l.count) return EMPTY_STRUCT;
    uint32_t at = l.start + i * l.step;
    BorgStruct s = {l.msg, l.seg, at, at + l.data_words, l.data_words, l.ptr_count};
    return s;
}

/* ---- Building -------------------------------------------------------------------------------- */

void borg_builder_init(BorgBuilder *b, uint8_t *buf, size_t cap) {
    memset(b, 0, sizeof *b);
    b->buf = buf;
    b->cap = buf ? cap & ~(size_t)7 : 0;
    b->owned = buf == NULL;
    b->used = 8; /* segment table */
    if (b->cap < 8 && !b->owned) b->status = BORG_PROTO_ERR_BUFFER;
}

void borg_builder_free(BorgBuilder *b) {
    if (b && b->owned) free(b->buf);
    if (b) { b->buf = NULL; b->cap = 0; }
}

/* Allocates zeroed words; returns the segment word index or UINT32_MAX on failure. */
static uint32_t alloc_words(BorgBuilder *b, uint64_t words) {
    if (b->status) return UINT32_MAX;
    if (words > 0x1FFFFFFFu || b->cap < b->used || (uint64_t)(b->cap - b->used) < words * 8u) {
        if (!b->owned || words > 0x1FFFFFFFu) { b->status = BORG_PROTO_ERR_BUFFER; return UINT32_MAX; }
        size_t want = b->cap ? b->cap : 256;
        while (want < b->used || (uint64_t)(want - b->used) < words * 8u) want *= 2;
        uint8_t *nb = (uint8_t *)realloc(b->buf, want);
        if (!nb) { b->status = BORG_PROTO_ERR_BUFFER; return UINT32_MAX; }
        b->buf = nb;
        b->cap = want;
    }
    uint32_t at = (uint32_t)((b->used - 8) / 8);
    memset(b->buf + b->used, 0, (size_t)words * 8u);
    b->used += (size_t)words * 8u;
    return at;
}

static uint8_t *seg_at(BorgBuilder *b, uint32_t w) { return b->buf + 8 + (size_t)w * 8u; }

static void set_ptr(BorgBuilder *b, uint32_t at, uint32_t target, uint64_t hi, uint32_t type) {
    int64_t off = (int64_t)target - (int64_t)at - 1;
    st64(seg_at(b, at), hi << 32 | (uint64_t)((uint32_t)off << 2 | type));
}

BorgStructBuilder borg_builder_root(BorgBuilder *b, uint16_t dw, uint16_t pc) {
    BorgStructBuilder s = {b, 0, 0, 0, 0};
    if (b->used != 8 || alloc_words(b, 1) == UINT32_MAX) {
        if (!b->status) b->status = BORG_PROTO_ERR_ARG;
        return s;
    }
    BorgStructBuilder root = {b, 0, 0, 0, 1};
    return borg_wr_struct(root, 0, dw, pc);
}

int borg_builder_finish(BorgBuilder *b, uint8_t kind, const uint8_t **out, size_t *out_len) {
    if (b->status) return b->status;
    const BorgMessageInfo *info = borg_message_info(kind);
    if (!info) return BORG_PROTO_ERR_KIND;
    if (b->used <= 8) return BORG_PROTO_ERR_ARG;
    st32(b->buf, 0);
    st32(b->buf + 4, (uint32_t)((b->used - 8) / 8));
    BorgMsg m;
    int rc = borg_msg_init(&m, b->buf, b->used);
    if (!rc) rc = borg_msg_validate(&m, info->desc);
    if (!rc && b->used > BORG_PROTO_MAX_FRAME_PAYLOAD) rc = BORG_PROTO_ERR_LIMIT;
    if (!rc && info->lane == BORG_LANE_L3_BULK && b->used > BORG_PROTO_BULK_MAX_PAYLOAD) rc = BORG_PROTO_ERR_LIMIT;
    if (rc) return rc;
    *out = b->buf;
    *out_len = b->used;
    return BORG_PROTO_OK;
}

static uint8_t *wr_data(BorgStructBuilder s, uint32_t off, uint32_t n) {
    if (s.b->status || off + n > 8u * s.data_words) return NULL;
    return seg_at(s.b, s.data) + off;
}
void borg_wr_u8(BorgStructBuilder s, uint32_t off, uint8_t v) {
    uint8_t *p = wr_data(s, off, 1);
    if (p) p[0] = v;
}
void borg_wr_u16(BorgStructBuilder s, uint32_t off, uint16_t v) {
    uint8_t *p = wr_data(s, off, 2);
    if (p) { p[0] = (uint8_t)v; p[1] = (uint8_t)(v >> 8); }
}
void borg_wr_u32(BorgStructBuilder s, uint32_t off, uint32_t v) {
    uint8_t *p = wr_data(s, off, 4);
    if (p) st32(p, v);
}
void borg_wr_u64(BorgStructBuilder s, uint32_t off, uint64_t v) {
    uint8_t *p = wr_data(s, off, 8);
    if (p) st64(p, v);
}
void borg_wr_bool(BorgStructBuilder s, uint32_t bit, bool v) {
    uint8_t *p = wr_data(s, bit / 8u, 1);
    if (p) p[0] = (uint8_t)((p[0] & ~(1u << (bit % 8u))) | ((unsigned)v << (bit % 8u)));
}

static void wr_blob(BorgStructBuilder s, uint32_t idx, const uint8_t *p, size_t len, int text) {
    if (s.b->status) return;
    if (idx >= s.ptr_count || (!p && len) || len > 0x1FFFFFF0u) { s.b->status = BORG_PROTO_ERR_ARG; return; }
    uint64_t n = (uint64_t)len + (text ? 1u : 0u);
    uint32_t at = alloc_words(s.b, (n + 7) / 8);
    if (at == UINT32_MAX) return;
    if (len) memcpy(seg_at(s.b, at), p, len);
    set_ptr(s.b, s.ptrs + idx, at, n << 3 | 2u, 1);
}
void borg_wr_text(BorgStructBuilder s, uint32_t idx, const char *p, size_t len) {
    wr_blob(s, idx, (const uint8_t *)p, len, 1);
}
void borg_wr_data(BorgStructBuilder s, uint32_t idx, const uint8_t *p, size_t len) {
    wr_blob(s, idx, p, len, 0);
}
BorgStructBuilder borg_wr_struct(BorgStructBuilder s, uint32_t idx, uint16_t dw, uint16_t pc) {
    BorgStructBuilder out = {s.b, 0, 0, 0, 0};
    if (s.b->status) return out;
    if (idx >= s.ptr_count) { s.b->status = BORG_PROTO_ERR_ARG; return out; }
    uint32_t at = alloc_words(s.b, (uint64_t)dw + pc);
    if (at == UINT32_MAX) return out;
    /* Zero-sized structs point at their own pointer word (offset -1), as libcapnp does. */
    set_ptr(s.b, s.ptrs + idx, dw + pc ? at : s.ptrs + idx, (uint64_t)pc << 16 | dw, 0);
    out.data = at; out.ptrs = at + dw; out.data_words = dw; out.ptr_count = pc;
    return out;
}
BorgListBuilder borg_wr_struct_list(BorgStructBuilder s, uint32_t idx, uint32_t n, uint16_t dw, uint16_t pc) {
    BorgListBuilder out = {s.b, 0, 0, 0, 0, 0};
    if (s.b->status) return out;
    uint64_t words = (uint64_t)n * ((uint64_t)dw + pc);
    if (idx >= s.ptr_count || n > 0x1FFFFFFFu || words > 0x1FFFFFFFu) { s.b->status = BORG_PROTO_ERR_ARG; return out; }
    uint32_t at = alloc_words(s.b, words + 1);
    if (at == UINT32_MAX) return out;
    st64(seg_at(s.b, at), (uint64_t)pc << 48 | (uint64_t)dw << 32 | (uint64_t)n << 2);
    set_ptr(s.b, s.ptrs + idx, at, words << 3 | 7u, 1);
    out.start = at + 1; out.count = n; out.step = (uint32_t)dw + pc; out.data_words = dw; out.ptr_count = pc;
    return out;
}
BorgListBuilder borg_wr_ptr_list(BorgStructBuilder s, uint32_t idx, uint32_t n) {
    BorgListBuilder out = {s.b, 0, 0, 0, 0, 0};
    if (s.b->status) return out;
    if (idx >= s.ptr_count || n > 0x1FFFFFFFu) { s.b->status = BORG_PROTO_ERR_ARG; return out; }
    uint32_t at = alloc_words(s.b, n);
    if (at == UINT32_MAX) return out;
    set_ptr(s.b, s.ptrs + idx, at, (uint64_t)n << 3 | 6u, 1);
    out.start = at; out.count = n; out.step = 1; out.ptr_count = 1;
    return out;
}
BorgStructBuilder borg_list_builder_elem(BorgListBuilder l, uint32_t i) {
    BorgStructBuilder s = {l.b, 0, 0, 0, 0};
    if (i >= l.count) { if (l.b && !l.b->status) l.b->status = BORG_PROTO_ERR_ARG; return s; }
    s.data = l.start + i * l.step;
    s.ptrs = s.data + l.data_words;
    s.data_words = l.data_words;
    s.ptr_count = l.ptr_count;
    return s;
}
'''


# ---------------------------------------------------------------------------------------------
# C11

C_SCALAR = {"bool": "bool", "uint8": "uint8_t", "uint16": "uint16_t", "uint32": "uint32_t", "uint64": "uint64_t",
            "int32": "int32_t", "enum": "uint16_t"}
C_RD = {8: "u8", 16: "u16", 32: "u32", 64: "u64"}
DESC_KIND = {"text": 1, "data": 2, "struct": 3, "list:struct": 4, "list:data": 5, "list:text": 6, "enum": 7}


def c_struct_type(name):
    return "Borg" + name


def c_fn(st):
    return "borg_" + st.snake


def desc_fields(model, st):
    """Fields the validator checks: every pointer plus closed enums."""
    res = []
    for f in st.fields:
        if f.is_ptr:
            kind = f"list:{f.elem['kind']}" if f.kind == "list" else f.kind
        elif f.kind == "enum" and model.enums[f.enum_name].get("closed"):
            kind = "enum"
        else:
            continue
        flags = (1 if f.optional else 0) | (2 if f.uuid_v7 else 0)
        res.append({"kind": DESC_KIND[kind], "flags": flags, "disc": 0xFFFF if f.disc is None else f.disc,
                    "slot": f.offset, "min": f.min_len or 0, "max": f.max_len or 0, "fixed": f.fixed_len or 0,
                    "count": f.max_count or 0,
                    "enum_count": len(model.enums[f.enum_name]["values"]) if kind == "enum" else 0,
                    "sub": f.struct_name, "field": f})
    return res


def list_struct_types(model):
    return sorted({f.struct_name for s in model.structs.values() for f in s.fields
                   if f.kind == "list" and f.elem["kind"] == "struct"})


def gen_c_header(model):
    o = []
    w = o.append
    w(f"""/* Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py from
 * proto/borg_proto_v2.capnp (file id {model.file_id}); do not edit.
 *
 * Zero-copy readers borrow the caller's buffer, zero-copy builders write into a caller buffer or
 * a growable heap arena. Every frame payload is one standard framed (or packed) Cap'n Proto
 * message whose root struct is selected by BorgFrameHeader.kind. No global state. */
#ifndef BORG_PROTO_H
#define BORG_PROTO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {{
#endif

#define BORG_PROTO_VERSION {model.version}u
#define BORG_PROTO_MAX_FRAME_PAYLOAD {model.max_payload}u
#define BORG_PROTO_BULK_MAX_PAYLOAD {model.bulk_max}u
#define BORG_PROTO_TRAVERSAL_LIMIT_WORDS {model.traversal}u
#define BORG_PROTO_NESTING_LIMIT {model.nesting}u
""")
    w("enum {")
    w(",\n".join(f"    BORG_PROTO_{n} = {v}" for n, v in STATUS))
    w("};\n")
    for e in model.enums.values():
        en = upper(e["name"])
        w(f"typedef uint16_t {c_struct_type(e['name'])};  /* {'closed' if e.get('closed') else 'open: keep unknown values'} */")
        w("enum {")
        w(",\n".join(f"    BORG_{en}_{upper(v)} = {i}" for i, v in enumerate(e["values"])))
        w("};")
        w(f"#define BORG_{en}_COUNT {len(e['values'])}u\n")
    w("enum {")
    w(",\n".join(f"    BORG_KIND_{m.upper} = {m.kind}" for m in model.messages))
    w("};\n")
    w(C_H_RT)
    for s in model.structs.values():
        T = c_struct_type(s.name)
        w(f"typedef struct {T} {{ BorgStruct s; }} {T};")
        w(f"typedef struct {T}Builder {{ BorgStructBuilder s; }} {T}Builder;")
    for n in list_struct_types(model):
        T = c_struct_type(n)
        w(f"typedef struct {T}List {{ BorgList l; }} {T}List;")
        w(f"typedef struct {T}ListBuilder {{ BorgListBuilder l; }} {T}ListBuilder;")
    w("")
    for s in model.structs.values():
        w(f"extern const BorgStructDesc {c_fn(s)}_desc;")
    w("""
static inline size_t borg_list_len(BorgList l) { return l.count; }
static inline BorgData borg_data_list_get(BorgList l, uint32_t i) { return borg_rd_data(borg_list_elem(l, i), 0); }
static inline BorgText borg_text_list_get(BorgList l, uint32_t i) { return borg_rd_text(borg_list_elem(l, i), 0); }
static inline void borg_data_list_set(BorgListBuilder l, uint32_t i, const uint8_t *p, size_t n) {
    borg_wr_data(borg_list_builder_elem(l, i), 0, p, n);
}
static inline void borg_text_list_set(BorgListBuilder l, uint32_t i, const char *p, size_t n) {
    borg_wr_text(borg_list_builder_elem(l, i), 0, p, n);
}
static inline int32_t borg_i32_(uint32_t u) { return u <= 0x7FFFFFFFu ? (int32_t)u : -(int32_t)(~u) - 1; }
""")
    for n in list_struct_types(model):
        T, f = c_struct_type(n), c_fn(model.structs[n])
        w(f"static inline size_t {f}_list_len({T}List l) {{ return l.l.count; }}")
        w(f"static inline {T} {f}_list_get({T}List l, uint32_t i) {{ {T} r = {{borg_list_elem(l.l, i)}}; return r; }}")
        w(f"static inline {T}Builder {f}_list_builder_get({T}ListBuilder l, uint32_t i) {{ {T}Builder r = {{borg_list_builder_elem(l.l, i)}}; return r; }}")
    w("")
    for s in model.structs.values():
        w(gen_c_struct(model, s))
    w("""#ifdef __cplusplus
}
#endif

#endif /* BORG_PROTO_H */""")
    return "\n".join(o) + "\n"


def gen_c_struct(model, s):
    T, fn = c_struct_type(s.name), c_fn(s)
    o = []
    w = o.append
    w(f"/* ---- {s.name}" + (f" (kind {s.kind}, {model.lane_name(s)}{', mutating' if s.mutating else ''})" if s.kind else "") + " */")
    w(f"#define BORG_{s.upper}_DATA_WORDS {s.data_words}u")
    w(f"#define BORG_{s.upper}_POINTERS {s.pointers}u")
    if s.kind:
        w(f"static inline {T} {fn}_root(const BorgMsg *m) {{ {T} r = {{borg_msg_root(m)}}; return r; }}")
        w(f"static inline {T}Builder {fn}_init_root(BorgBuilder *b) {{ {T}Builder r = {{borg_builder_root(b, {s.data_words}, {s.pointers})}}; return r; }}")
    if s.union_fields:
        w("enum { " + ", ".join(f"BORG_{s.upper}_{upper(f.name)} = {f.disc}" for f in s.union_fields) + " };")
        w(f"static inline uint16_t {fn}_which({T} r) {{ return borg_rd_u16(r.s, {2 * s.disc_offset}u); }}")
    for f in s.fields:
        g = f"{fn}_{f.snake}"
        guard = f"{fn}_which(r) == {f.disc} && " if f.disc is not None else ""
        setdisc = f"borg_wr_u16(b.s, {2 * s.disc_offset}u, {f.disc}u); " if f.disc is not None else ""
        if not f.is_ptr:
            ct = C_SCALAR[f.kind]
            if f.kind == "bool":
                w(f"static inline bool {g}({T} r) {{ return {guard}borg_rd_bool(r.s, {f.offset}u){'' if not f.default else ' == 0'}; }}")
                w(f"static inline void {fn}_set_{f.snake}({T}Builder b, bool v) {{ {setdisc}borg_wr_bool(b.s, {f.offset}u, {'v' if not f.default else '!v'}); }}")
                continue
            rd = C_RD[f.bits]
            x = f" ^ {f.default_bits}u" if f.default else ""
            raw = f"borg_rd_{rd}(r.s, {f.byte_offset}u){x}"
            val = f"borg_i32_((uint32_t)({raw}))" if f.kind == "int32" else f"({ct})({raw})"
            body = f"({fn}_which(r) == {f.disc}) ? {val} : ({ct}){f.default}" if f.disc is not None else val
            w(f"static inline {ct} {g}({T} r) {{ return {body}; }}")
            utype = {8: "uint8_t", 16: "uint16_t", 32: "uint32_t", 64: "uint64_t"}[f.bits]
            w(f"static inline void {fn}_set_{f.snake}({T}Builder b, {ct} v) {{ {setdisc}borg_wr_{rd}(b.s, {f.byte_offset}u, ({utype})(({utype})v{x})); }}")
            continue
        idx = f.offset
        if f.kind in ("text", "data"):
            R = "BorgText" if f.kind == "text" else "BorgData"
            empty = "{\"\", 0}" if f.kind == "text" else "{NULL, 0}"
            if guard:
                w(f"static inline {R} {g}({T} r) {{ {R} e = {empty}; return {guard[:-4]} ? borg_rd_{f.kind}(r.s, {idx}u) : e; }}")
            else:
                w(f"static inline {R} {g}({T} r) {{ return borg_rd_{f.kind}(r.s, {idx}u); }}")
            ptype = "const char *" if f.kind == "text" else "const uint8_t *"
            w(f"static inline void {fn}_set_{f.snake}({T}Builder b, {ptype}p, size_t n) {{ {setdisc}borg_wr_{f.kind}(b.s, {idx}u, p, n); }}")
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            U = c_struct_type(S.name)
            if guard:
                w(f"static inline {U} {g}({T} r) {{ {U} x = {{borg_rd_struct(r.s, {idx}u)}}; if (!({guard[:-4]})) x.s.data_words = x.s.ptr_count = 0; return x; }}")
            else:
                w(f"static inline {U} {g}({T} r) {{ {U} x = {{borg_rd_struct(r.s, {idx}u)}}; return x; }}")
            w(f"static inline {U}Builder {fn}_init_{f.snake}({T}Builder b) {{ {setdisc}{U}Builder x = {{borg_wr_struct(b.s, {idx}u, {S.data_words}, {S.pointers})}}; return x; }}")
        else:
            e = f.elem["kind"]
            if e == "struct":
                S = model.structs[f.elem["name"]]
                U = c_struct_type(S.name)
                w(f"static inline {U}List {g}({T} r) {{ {U}List x = {{borg_rd_list(r.s, {idx}u)}}; return x; }}")
                w(f"static inline {U}ListBuilder {fn}_init_{f.snake}({T}Builder b, uint32_t n) {{ {U}ListBuilder x = {{borg_wr_struct_list(b.s, {idx}u, n, {S.data_words}, {S.pointers})}}; return x; }}")
            else:
                w(f"static inline BorgList {g}({T} r) {{ return borg_rd_list(r.s, {idx}u); }}")
                w(f"static inline BorgListBuilder {fn}_init_{f.snake}({T}Builder b, uint32_t n) {{ return borg_wr_ptr_list(b.s, {idx}u, n); }}")
        w(f"static inline bool {fn}_has_{f.snake}({T} r) {{ return {guard}borg_rd_has(r.s, {idx}u); }}")
    return "\n".join(o) + "\n"


def gen_c_source(model):
    o = []
    w = o.append
    w("/* Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py; do not edit. */")
    w('#include "borg_proto.h"')
    rt = C_C_RT.replace("@STATUS_NAMES@", "\n".join(f'    case BORG_PROTO_{n}: return "{n}";' for n, _ in STATUS))
    w(rt)
    w("/* ---- Schema descriptors (validation tables) ----------------------------------------------- */\n")
    for s in model.structs.values():
        fs = desc_fields(model, s)
        if fs:
            w(f"static const BorgFieldDesc {c_fn(s)}_fields[] = {{")
            for d in fs:
                sub = f"&{c_fn(model.structs[d['sub']])}_desc" if d["sub"] else "NULL"
                w(f"    {{{d['kind']}, {d['flags']}, {d['disc']}, {d['slot']}, {d['min']}, {d['max']}, {d['fixed']}, "
                  f"{d['count']}, {d['enum_count']}, {sub}}}, /* {d['field'].name} */")
            w("};")
        w(f"const BorgStructDesc {c_fn(s)}_desc = {{\"{s.name}\", {s.data_words}, {s.pointers}, "
          f"{1 if s.disc_count else 0}, {s.disc_offset}, {len(fs)}, {c_fn(s) + '_fields' if fs else 'NULL'}}};")
    w("\nstatic const BorgMessageInfo MESSAGES[] = {")
    for m in model.messages:
        w(f"    {{{m.kind}, {m.lane}, {1 if m.mutating else 0}, {m.direction}, \"{m.name}\", &{c_fn(m)}_desc}},")
    w("};\n")
    w("""const BorgMessageInfo *borg_message_info(uint8_t kind) {
    for (size_t i = 0; i < sizeof MESSAGES / sizeof MESSAGES[0]; i++)
        if (MESSAGES[i].kind == kind) return &MESSAGES[i];
    return NULL;
}""")
    return "\n".join(o) + "\n"


def c_bytes_literal(b):
    out = []
    for x in b:
        c = chr(x)
        if c == '"' or c == "\\":
            out.append("\\" + c)
        elif 0x20 <= x < 0x7F and c != "?":
            out.append(c)
        else:
            out.append(f"\\{x:03o}")
    return '"' + "".join(out) + '"'


def c_scalar_literal(f, v):
    if f.kind == "bool":
        return "true" if v else "false"
    if f.kind == "uint64":
        return f"UINT64_C({v})"
    if f.kind == "int32":
        return f"(int32_t)({v})"
    return f"{v}u"


class _Names:
    def __init__(self):
        self.n = 0

    def __call__(self, p):
        self.n += 1
        return f"{p}{self.n}"


def c_emit_build(model, st, var, val, w, ind, names):
    fn = c_fn(st)
    by = {f.name: f for f in st.fields}
    for name, v in val.items():
        f = by[name]
        if not f.is_ptr:
            w(f"{ind}{fn}_set_{f.snake}({var}, {c_scalar_literal(f, v)});")
        elif f.kind == "text":
            b = v.encode()
            w(f"{ind}{fn}_set_{f.snake}({var}, {c_bytes_literal(b)}, {len(b)});")
        elif f.kind == "data":
            w(f"{ind}{fn}_set_{f.snake}({var}, (const uint8_t *){c_bytes_literal(v)}, {len(v)});")
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            c = names("s")
            w(f"{ind}{{")
            w(f"{ind}    {c_struct_type(S.name)}Builder {c} = {fn}_init_{f.snake}({var});")
            c_emit_build(model, S, c, v, w, ind + "    ", names)
            w(f"{ind}}}")
        else:
            e = f.elem["kind"]
            lv = names("l")
            w(f"{ind}{{")
            if e == "struct":
                S = model.structs[f.elem["name"]]
                w(f"{ind}    {c_struct_type(S.name)}ListBuilder {lv} = {fn}_init_{f.snake}({var}, {len(v)});")
                for i, x in enumerate(v):
                    c = names("e")
                    w(f"{ind}    {{")
                    w(f"{ind}        {c_struct_type(S.name)}Builder {c} = {c_fn(S)}_list_builder_get({lv}, {i});")
                    c_emit_build(model, S, c, x, w, ind + "        ", names)
                    w(f"{ind}    }}")
            else:
                w(f"{ind}    BorgListBuilder {lv} = {fn}_init_{f.snake}({var}, {len(v)});")
                for i, x in enumerate(v):
                    if e == "data":
                        w(f"{ind}    borg_data_list_set({lv}, {i}, (const uint8_t *){c_bytes_literal(x)}, {len(x)});")
                    else:
                        b = x.encode()
                        w(f"{ind}    borg_text_list_set({lv}, {i}, {c_bytes_literal(b)}, {len(b)});")
            w(f"{ind}}}")


def gen_c_dump(model, s):
    T, fn = c_struct_type(s.name), c_fn(s)
    o = [f"static void dump_{s.snake}(Out *o, {T} r) {{", "    put(o, \"{\");"]
    w = o.append
    first = True

    def key(name):
        nonlocal first
        w(f"    put(o, \"{'' if first else ','}\\\"{name}\\\":\");")
        first = False
    if s.union_fields:
        key("which")
        w(f"    put_u64(o, {fn}_which(r));")
        w(f"    switch ({fn}_which(r)) {{")
        for f in s.union_fields:
            w(f"    case {f.disc}:")
            w(f"        put(o, \",\\\"{f.name}\\\":\");")
            w("        " + c_dump_value(model, s, f, f"{fn}_{f.snake}(r)", f"{fn}_has_{f.snake}(r)").strip())
            w("        break;")
        w("    default: break;")
        w("    }")
    for f in s.fields:
        if f.disc is not None:
            continue
        key(f.name)
        w("    " + c_dump_value(model, s, f, f"{fn}_{f.snake}(r)", f"{fn}_has_{f.snake}(r)").strip())
    w("    put(o, \"}\");")
    w("}")
    return "\n".join(o)


def c_dump_value(model, s, f, expr, has):
    if f.kind == "bool":
        return f"put(o, {expr} ? \"true\" : \"false\");"
    if f.kind == "int32":
        return f"put_i64(o, {expr});"
    if not f.is_ptr:
        return f"put_u64(o, {expr});"
    if f.kind == "text":
        return f"if ({has}) put_text(o, {expr}); else put(o, \"null\");"
    if f.kind == "data":
        return f"if ({has}) put_hex(o, {expr}); else put(o, \"null\");"
    if f.kind == "struct":
        return f"if ({has}) dump_{snake(f.struct_name)}(o, {expr}); else put(o, \"null\");"
    e = f.elem["kind"]
    if e == "struct":
        S = model.structs[f.elem["name"]]
        body = f"dump_{S.snake}(o, {c_fn(S)}_list_get(l, i));"
    elif e == "data":
        body = "put_hex(o, borg_data_list_get(l, i));"
    else:
        body = "put_text(o, borg_text_list_get(l, i));"
    lt = f"{c_struct_type(f.elem['name'])}List" if e == "struct" else "BorgList"
    get = "l.l.count" if e == "struct" else "l.count"
    return (f"if ({has}) {{ {lt} l = {expr}; put(o, \"[\"); for (uint32_t i = 0; i < {get}; i++) {{ "
            f"if (i) put(o, \",\"); {body.replace('(l, i)', '(l, i)')} }} put(o, \"]\"); }} else put(o, \"null\");")


C_TEST_RT = r"""
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct Out { char *buf; size_t len, cap; } Out;

static void put_n(Out *o, const char *s, size_t n) {
    if (o->len + n + 1 > o->cap) {
        size_t cap = o->cap ? o->cap : 1024;
        while (o->len + n + 1 > cap) cap *= 2;
        char *nb = (char *)realloc(o->buf, cap);
        if (!nb) abort();
        o->buf = nb;
        o->cap = cap;
    }
    memcpy(o->buf + o->len, s, n);
    o->len += n;
    o->buf[o->len] = 0;
}
static void put(Out *o, const char *s) { put_n(o, s, strlen(s)); }
static void put_u64(Out *o, uint64_t v) {
    char b[32];
    snprintf(b, sizeof b, "%" PRIu64, v);
    put(o, b);
}
static void put_i64(Out *o, int64_t v) {
    char b[32];
    snprintf(b, sizeof b, "%" PRId64, v);
    put(o, b);
}
static void put_hex(Out *o, BorgData d) {
    static const char hx[] = "0123456789abcdef";
    put(o, "\"");
    for (size_t i = 0; i < d.len; i++) {
        char b[2] = {hx[d.ptr[i] >> 4], hx[d.ptr[i] & 15]};
        put_n(o, b, 2);
    }
    put(o, "\"");
}
/* JSON string escaping identical to Python json.dumps(ensure_ascii=False). */
static void put_text(Out *o, BorgText t) {
    put(o, "\"");
    for (size_t i = 0; i < t.len; i++) {
        unsigned char c = (unsigned char)t.ptr[i];
        char b[8];
        switch (c) {
        case '"': put(o, "\\\""); break;
        case '\\': put(o, "\\\\"); break;
        case '\n': put(o, "\\n"); break;
        case '\r': put(o, "\\r"); break;
        case '\t': put(o, "\\t"); break;
        case '\b': put(o, "\\b"); break;
        case '\f': put(o, "\\f"); break;
        default:
            if (c < 0x20) { snprintf(b, sizeof b, "\\u%04x", c); put(o, b); }
            else put_n(o, (const char *)&c, 1);
        }
    }
    put(o, "\"");
}
static void print_hex(const uint8_t *p, size_t n) {
    for (size_t i = 0; i < n; i++) printf("%02x", p[i]);
}
static int unhex(const char *s, uint8_t *out, size_t cap, size_t *n) {
    size_t len = strlen(s);
    if (len % 2 || len / 2 > cap) return -1;
    for (size_t i = 0; i < len / 2; i++) {
        unsigned v;
        if (sscanf(s + 2 * i, "%2x", &v) != 1) return -1;
        out[i] = (uint8_t)v;
    }
    *n = len / 2;
    return 0;
}

static int failures, checks;
#define CHECK(cond, ...) do { checks++; if (!(cond)) { failures++; fprintf(stderr, "FAIL %s:%d: ", __FILE__, __LINE__); \
    fprintf(stderr, __VA_ARGS__); fputc('\n', stderr); } } while (0)
"""


def gen_c_test(model, vecs):
    o = ["/* Borg Protocol v2 C11 codec tests and interop harness. GENERATED by tools/gen_capnp.py.",
         " *   test_borg_proto           self-test: build, validate, read back, pack/unpack every vector",
         " *   test_borg_proto encode    print `name kind hex packed_hex` for every vector",
         " *   test_borg_proto decode    read `kind lane packed hex` lines, print `STATUS json` */",
         '#include "borg_proto.h"', C_TEST_RT]
    w = o.append
    for s in model.structs.values():
        w(f"static void dump_{s.snake}(Out *o, {c_struct_type(s.name)} r);")
    for s in model.structs.values():
        w(gen_c_dump(model, s))
    w("\nstatic void dump_kind(Out *o, uint8_t kind, const BorgMsg *m) {\n    switch (kind) {")
    for m in model.messages:
        w(f"    case {m.kind}: dump_{m.snake}(o, {c_fn(m)}_root(m)); break;")
    w("    default: put(o, \"null\"); break;\n    }\n}\n")
    for i, v in enumerate(vecs):
        st = model.structs[v["struct"]]
        w(f"static void build_{i}(BorgBuilder *b) {{ /* {v['name']} */")
        w(f"    {c_struct_type(st.name)}Builder r = {c_fn(st)}_init_root(b);")
        c_emit_build(model, st, "r", v["value"], w, "    ", _Names())
        w("}")
    w("\ntypedef struct Vector { const char *name; uint8_t kind; void (*build)(BorgBuilder *); const char *json; } Vector;")
    w("static const Vector VECTORS[] = {")
    for i, v in enumerate(vecs):
        js = canonical(expected_json(model, model.structs[v["struct"]], v["value"]))
        w(f"    {{\"{v['name']}\", {v['kind']}, build_{i},\n     {c_bytes_literal(js.encode())}}},")
    w("};")
    w("#define NVEC (sizeof VECTORS / sizeof VECTORS[0])")
    w(C_TEST_MAIN)
    return "\n".join(o) + "\n"


C_TEST_MAIN = r"""
static uint8_t BUF[1 << 17], PACKED[1 << 18], SCRATCH[1 << 18];

static int self_test(void) {
    for (size_t i = 0; i < NVEC; i++) {
        const Vector *v = &VECTORS[i];
        const BorgMessageInfo *info = borg_message_info(v->kind);
        BorgBuilder b;
        borg_builder_init(&b, BUF, sizeof BUF);
        v->build(&b);
        const uint8_t *msg = NULL;
        size_t len = 0;
        int rc = borg_builder_finish(&b, v->kind, &msg, &len);
        CHECK(rc == BORG_PROTO_OK, "%s: finish %s", v->name, borg_status_name(rc));
        if (rc) continue;
        BorgMsg m;
        rc = borg_decode_frame(&m, v->kind, info->lane, msg, len);
        CHECK(rc == BORG_PROTO_OK, "%s: decode %s", v->name, borg_status_name(rc));
        Out o = {NULL, 0, 0};
        dump_kind(&o, v->kind, &m);
        CHECK(o.buf && strcmp(o.buf, v->json) == 0, "%s: dump\n got  %s\n want %s", v->name, o.buf, v->json);
        free(o.buf);

        /* Heap arena builder yields identical bytes. */
        BorgBuilder a;
        borg_builder_init(&a, NULL, 0);
        v->build(&a);
        const uint8_t *amsg = NULL;
        size_t alen = 0;
        rc = borg_builder_finish(&a, v->kind, &amsg, &alen);
        CHECK(rc == BORG_PROTO_OK && alen == len && memcmp(amsg, msg, len) == 0, "%s: arena", v->name);
        borg_builder_free(&a);

        /* A too-small caller buffer fails cleanly. */
        uint8_t small[64];
        BorgBuilder sb;
        borg_builder_init(&sb, small, sizeof small);
        v->build(&sb);
        rc = borg_builder_finish(&sb, v->kind, &amsg, &alen);
        CHECK(len <= sizeof small ? rc == BORG_PROTO_OK : rc == BORG_PROTO_ERR_BUFFER, "%s: small buffer %s", v->name,
              borg_status_name(rc));

        /* Packed round trip. */
        size_t plen = 0, ulen = 0;
        rc = borg_pack(msg, len, PACKED, sizeof PACKED, &plen);
        CHECK(rc == BORG_PROTO_OK && plen <= BORG_PROTO_PACK_BOUND(len), "%s: pack", v->name);
        rc = borg_unpack(PACKED, plen, SCRATCH, sizeof SCRATCH, &ulen);
        CHECK(rc == BORG_PROTO_OK && ulen == len && memcmp(SCRATCH, msg, len) == 0, "%s: unpack", v->name);
        BorgMsg pm;
        if (plen <= BORG_PROTO_MAX_FRAME_PAYLOAD) {
            rc = borg_decode_frame_packed(&pm, v->kind, info->lane, PACKED, plen, SCRATCH, sizeof SCRATCH);
            CHECK(rc == BORG_PROTO_OK, "%s: decode packed %s", v->name, borg_status_name(rc));
        }
        /* Every truncation is rejected without reading out of bounds. */
        for (size_t cut = 0; cut < len; cut += 1 + cut / 4) {
            BorgMsg tm;
            CHECK(borg_decode_frame(&tm, v->kind, info->lane, msg, cut) != BORG_PROTO_OK, "%s: truncated at %zu", v->name, cut);
        }
        /* Wrong lane and unknown kinds are rejected. */
        CHECK(borg_decode_frame(&m, v->kind, (uint8_t)((info->lane + 1) & 3), msg, len) == BORG_PROTO_ERR_LANE, "%s: lane", v->name);
    }
    CHECK(borg_message_info(0) == NULL && borg_message_info(255) == NULL, "unknown kinds");
    printf("C11 borg_proto: %d checks, %d failures\n", checks, failures);
    return failures != 0;
}

static int encode_mode(void) {
    for (size_t i = 0; i < NVEC; i++) {
        const Vector *v = &VECTORS[i];
        BorgBuilder b;
        borg_builder_init(&b, BUF, sizeof BUF);
        v->build(&b);
        const uint8_t *msg = NULL;
        size_t len = 0, plen = 0;
        int rc = borg_builder_finish(&b, v->kind, &msg, &len);
        if (!rc) rc = borg_pack(msg, len, PACKED, sizeof PACKED, &plen);
        if (rc) { fprintf(stderr, "%s: %s\n", v->name, borg_status_name(rc)); return 1; }
        printf("%s %u ", v->name, v->kind);
        print_hex(msg, len);
        putchar(' ');
        print_hex(PACKED, plen);
        putchar('\n');
    }
    return 0;
}

static int decode_mode(void) {
    static char line[1 << 20];
    while (fgets(line, sizeof line, stdin)) {
        unsigned kind, lane, packed;
        static char hex[1 << 20];
        size_t n = 0;
        hex[0] = 0;
        if (sscanf(line, "%u %u %u %1048575s", &kind, &lane, &packed, hex) < 3 || unhex(hex, BUF, sizeof BUF, &n)) {
            printf("BAD_INPUT\n");
            continue;
        }
        BorgMsg m;
        int rc = packed ? borg_decode_frame_packed(&m, (uint8_t)kind, (uint8_t)lane, BUF, n, SCRATCH, sizeof SCRATCH)
                        : borg_decode_frame(&m, (uint8_t)kind, (uint8_t)lane, BUF, n);
        if (rc) { printf("%s\n", borg_status_name(rc)); continue; }
        Out o = {NULL, 0, 0};
        dump_kind(&o, (uint8_t)kind, &m);
        printf("OK %s\n", o.buf);
        free(o.buf);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "encode") == 0) return encode_mode();
    if (argc > 1 && strcmp(argv[1], "decode") == 0) return decode_mode();
    return self_test();
}
"""

TS_RT = r'''
export class ProtoError extends Error {
  readonly status: number;
  constructor(status: number) {
    super(statusName(status));
    this.status = status;
  }
}

export function statusName(status: number): string {
  for (const [k, v] of Object.entries(Status)) if (v === status) return k;
  return "ERR_UNKNOWN";
}

function fail(status: number): never {
  throw new ProtoError(status);
}

const MAX_SEGMENTS = 64;
const UTF8 = new TextDecoder("utf-8", { fatal: true });
const UTF8_LOOSE = new TextDecoder("utf-8");
const UTF8_ENC = new TextEncoder();

/** A received message. Borrows the caller's bytes; never copies segments. */
export class Message {
  readonly segs: DataView[];
  readonly bytes: Uint8Array[];
  traversalLimitWords = TRAVERSAL_LIMIT_WORDS;
  nestingLimit = NESTING_LIMIT;

  private constructor(segs: DataView[], bytes: Uint8Array[]) {
    this.segs = segs;
    this.bytes = bytes;
  }

  /** Parses the standard segment table (no copy). Throws ProtoError. */
  static parse(buf: Uint8Array): Message {
    if (buf.length < 8) fail(Status.ERR_TRUNCATED);
    const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
    const count = dv.getUint32(0, true) + 1;
    if (count > MAX_SEGMENTS) fail(Status.ERR_LIMIT);
    const header = (4 * (count + 1) + 7) & ~7;
    if (buf.length < header) fail(Status.ERR_TRUNCATED);
    let total = header;
    const segs: DataView[] = [];
    const bytes: Uint8Array[] = [];
    for (let i = 0; i < count; i++) {
      const words = dv.getUint32(4 + 4 * i, true);
      if (total + words * 8 > buf.length) fail(Status.ERR_TRUNCATED);
      bytes.push(buf.subarray(total, total + words * 8));
      segs.push(new DataView(buf.buffer, buf.byteOffset + total, words * 8));
      total += words * 8;
    }
    if (total !== buf.length) fail(Status.ERR_FORMAT);
    if (segs[0]!.byteLength === 0) fail(Status.ERR_BOUNDS);
    return new Message(segs, bytes);
  }

  words(seg: number): number {
    return this.segs[seg]!.byteLength / 8;
  }

  root(): Struct {
    return new Struct(this, 0, 0, 0, 0, 1).struct(0);
  }

  /** Validates the whole reachable message against desc (bounds, limits, schema constraints). */
  validate(desc: StructDesc): void {
    const w = new Walk(this);
    w.struct(0, 0, desc, 0);
  }
}

interface Resolved {
  seg: number;
  lo: number;
  hi: number;
  at: number;
}

function lo32(m: Message, seg: number, idx: number): number {
  return m.segs[seg]!.getUint32(idx * 8, true);
}
function hi32(m: Message, seg: number, idx: number): number {
  return m.segs[seg]!.getUint32(idx * 8 + 4, true);
}
function isNull(m: Message, seg: number, idx: number): boolean {
  return lo32(m, seg, idx) === 0 && hi32(m, seg, idx) === 0;
}

/** Resolves the pointer at (seg, idx), following far pointers. Throws ProtoError. */
function resolve(m: Message, seg: number, idx: number): Resolved {
  const lo = lo32(m, seg, idx);
  const hi = hi32(m, seg, idx);
  if ((lo & 3) !== 2) return { seg, lo, hi, at: idx + 1 + ((lo | 0) >> 2) };
  const sid = hi;
  const pad = lo >>> 3;
  if (sid >= m.segs.length) fail(Status.ERR_BOUNDS);
  if ((lo & 4) === 0) {
    if (pad + 1 > m.words(sid)) fail(Status.ERR_BOUNDS);
    const qlo = lo32(m, sid, pad);
    if ((qlo & 3) === 2) fail(Status.ERR_FORMAT);
    return { seg: sid, lo: qlo, hi: hi32(m, sid, pad), at: pad + 1 + ((qlo | 0) >> 2) };
  }
  if (pad + 2 > m.words(sid)) fail(Status.ERR_BOUNDS);
  const llo = lo32(m, sid, pad);
  const tlo = lo32(m, sid, pad + 1);
  if ((llo & 7) !== 2 || (tlo & 3) === 2) fail(Status.ERR_FORMAT);
  const sid2 = hi32(m, sid, pad);
  if (sid2 >= m.segs.length) fail(Status.ERR_BOUNDS);
  return { seg: sid2, lo: tlo, hi: hi32(m, sid, pad + 1), at: llo >>> 3 };
}

function inBounds(m: Message, seg: number, at: number, words: number): boolean {
  return at >= 0 && at <= m.words(seg) && words <= m.words(seg) - at;
}

interface ListInfo {
  seg: number;
  at: number;
  count: number;
  words: number;
  es: number;
  dw: number;
  pc: number;
}

const ELEM_BITS = [0, 1, 8, 16, 32, 64];

function listInfo(m: Message, r: Resolved): ListInfo {
  const es = r.hi & 7;
  let count = r.hi >>> 3;
  if (es === 7) {
    if (!inBounds(m, r.seg, r.at, count + 1)) fail(Status.ERR_BOUNDS);
    const tlo = lo32(m, r.seg, r.at);
    const thi = hi32(m, r.seg, r.at);
    if ((tlo & 3) !== 0) fail(Status.ERR_FORMAT);
    const words = count;
    count = tlo >>> 2;
    const dw = thi & 0xffff;
    const pc = thi >>> 16;
    if (count * (dw + pc) > words) fail(Status.ERR_BOUNDS);
    return { seg: r.seg, at: r.at + 1, count, words, es, dw, pc };
  }
  const words = es === 6 ? count : Math.ceil((count * ELEM_BITS[es]!) / 64);
  if (!inBounds(m, r.seg, r.at, words)) fail(Status.ERR_BOUNDS);
  return { seg: r.seg, at: r.at, count, words, es, dw: 0, pc: es === 6 ? 1 : 0 };
}

/** Validator descriptor tables (generated). */
export interface FieldDesc {
  kind: number;
  flags: number;
  disc: number;
  slot: number;
  minLen: number;
  maxLen: number;
  fixedLen: number;
  maxCount: number;
  enumCount: number;
  sub: StructDesc | null;
}
export interface StructDesc {
  name: string;
  dataWords: number;
  ptrCount: number;
  hasUnion: boolean;
  discOffset: number;
  fields: FieldDesc[];
}

const K_TEXT = 1, K_DATA = 2, K_STRUCT = 3, K_LIST_STRUCT = 4, K_LIST_DATA = 5, K_LIST_TEXT = 6, K_ENUM = 7;
const F_OPTIONAL = 1, F_UUID_V7 = 2;

function utf8Ok(b: Uint8Array): boolean {
  try {
    UTF8.decode(b);
    return true;
  } catch {
    return false;
  }
}

class Walk {
  readonly m: Message;
  left: number;
  constructor(m: Message) {
    this.m = m;
    this.left = m.traversalLimitWords;
  }

  spend(words: number): void {
    if (words > this.left) fail(Status.ERR_TRAVERSAL);
    this.left -= words;
  }

  any(seg: number, idx: number, depth: number): void {
    const m = this.m;
    if (isNull(m, seg, idx)) return;
    if (depth >= m.nestingLimit) fail(Status.ERR_NESTING);
    const r = resolve(m, seg, idx);
    const type = r.lo & 3;
    if (type === 0) {
      const dw = r.hi & 0xffff, pc = r.hi >>> 16;
      if (!inBounds(m, r.seg, r.at, dw + pc)) fail(Status.ERR_BOUNDS);
      this.spend(dw + pc);
      for (let i = 0; i < pc; i++) this.any(r.seg, r.at + dw + i, depth + 1);
      return;
    }
    if (type !== 1) fail(Status.ERR_FORMAT);
    const li = listInfo(m, r);
    const per = li.dw + li.pc;
    this.spend(li.es === 7 ? li.words + 1 + (per ? 0 : li.count) : li.es === 0 ? li.count : li.words);
    if (li.es < 6) return;
    for (let i = 0; i < li.count; i++)
      for (let p = 0; p < li.pc; p++) this.any(li.seg, li.at + i * per + li.dw + p, depth + 1);
  }

  blob(seg: number, idx: number, f: FieldDesc, text: boolean, depth: number): void {
    const m = this.m;
    if (isNull(m, seg, idx)) {
      if (f.flags & F_OPTIONAL) return;
      if (f.minLen || f.fixedLen || f.flags & F_UUID_V7) fail(Status.ERR_VALUE);
      return;
    }
    if (depth >= m.nestingLimit) fail(Status.ERR_NESTING);
    const r = resolve(m, seg, idx);
    if ((r.lo & 3) !== 1 || (r.hi & 7) !== 2) fail(Status.ERR_FORMAT);
    const li = listInfo(m, r);
    this.spend(li.words);
    let b = m.bytes[li.seg]!.subarray(li.at * 8, li.at * 8 + li.count);
    if (text) {
      if (b.length === 0 || b[b.length - 1] !== 0) fail(Status.ERR_FORMAT);
      b = b.subarray(0, b.length - 1);
    }
    checkBlob(f, b, text);
  }

  struct(seg: number, idx: number, d: StructDesc, depth: number): void {
    const m = this.m;
    if (isNull(m, seg, idx)) return this.body(0, 0, 0, 0, d, depth);
    if (depth >= m.nestingLimit) fail(Status.ERR_NESTING);
    const r = resolve(m, seg, idx);
    if ((r.lo & 3) !== 0) fail(Status.ERR_FORMAT);
    const dw = r.hi & 0xffff, pc = r.hi >>> 16;
    if (!inBounds(m, r.seg, r.at, dw + pc)) fail(Status.ERR_BOUNDS);
    this.spend(dw + pc);
    this.body(r.seg, r.at, dw, pc, d, depth + 1);
  }

  list(seg: number, idx: number, f: FieldDesc, depth: number): void {
    const m = this.m;
    if (isNull(m, seg, idx)) return;
    if (depth >= m.nestingLimit) fail(Status.ERR_NESTING);
    const r = resolve(m, seg, idx);
    if ((r.lo & 3) !== 1) fail(Status.ERR_FORMAT);
    const es = r.hi & 7;
    if (es !== (f.kind === K_LIST_STRUCT ? 7 : 6)) fail(Status.ERR_FORMAT);
    const li = listInfo(m, r);
    if (li.count > f.maxCount) fail(Status.ERR_LIMIT);
    const per = li.dw + li.pc;
    this.spend(es === 7 ? li.words + 1 + (per ? 0 : li.count) : li.words);
    for (let i = 0; i < li.count; i++) {
      const at = li.at + i * per;
      if (f.kind === K_LIST_STRUCT) this.body(li.seg, at, li.dw, li.pc, f.sub!, depth + 1);
      else this.blob(li.seg, at, f, f.kind === K_LIST_TEXT, depth + 1);
    }
  }

  body(seg: number, data: number, dw: number, pc: number, d: StructDesc, depth: number): void {
    const s = new Struct(this.m, seg, data, data + dw, dw, pc);
    const which = d.hasUnion ? s.u16(2 * d.discOffset) : 0xffff;
    const claimed = new Set<number>();
    for (const f of d.fields) {
      if (f.disc !== 0xffff && f.disc !== which) continue;
      if (f.kind === K_ENUM) {
        if (s.u16(2 * f.slot) >= f.enumCount) fail(Status.ERR_VALUE);
        continue;
      }
      if (f.slot >= pc) {
        if (f.kind === K_TEXT || f.kind === K_DATA) {
          if (!(f.flags & F_OPTIONAL) && (f.minLen || f.fixedLen || f.flags & F_UUID_V7)) fail(Status.ERR_VALUE);
        } else if (f.kind === K_STRUCT) {
          this.body(0, 0, 0, 0, f.sub!, depth);
        }
        continue;
      }
      claimed.add(f.slot);
      const at = data + dw + f.slot;
      if (f.kind === K_TEXT) this.blob(seg, at, f, true, depth);
      else if (f.kind === K_DATA) this.blob(seg, at, f, false, depth);
      else if (f.kind === K_STRUCT) this.struct(seg, at, f.sub!, depth);
      else this.list(seg, at, f, depth);
    }
    for (let i = 0; i < pc; i++) if (!claimed.has(i)) this.any(seg, data + dw + i, depth);
  }
}

function checkBlob(f: FieldDesc, b: Uint8Array, text: boolean): void {
  if (f.maxLen && b.length > f.maxLen) fail(Status.ERR_LIMIT);
  if (b.length < f.minLen || (f.fixedLen && b.length !== f.fixedLen)) fail(Status.ERR_VALUE);
  if (f.flags & F_UUID_V7 && (b.length !== 16 || b[6]! >> 4 !== 7 || (b[8]! & 0xc0) !== 0x80)) fail(Status.ERR_VALUE);
  if (text && !utf8Ok(b)) fail(Status.ERR_UTF8);
}

const EMPTY = new Uint8Array(0);

/** Zero-copy struct view. Accessors are bounds-checked and return defaults on malformed input. */
export class Struct {
  readonly m: Message | null;
  readonly seg: number;
  readonly data: number;
  readonly ptrs: number;
  readonly dataWords: number;
  readonly ptrCount: number;

  constructor(m: Message | null, seg: number, data: number, ptrs: number, dataWords: number, ptrCount: number) {
    this.m = m;
    this.seg = seg;
    this.data = data;
    this.ptrs = ptrs;
    this.dataWords = dataWords;
    this.ptrCount = ptrCount;
  }

  private dv(off: number, n: number): DataView | null {
    return this.m && off + n <= this.dataWords * 8 ? this.m.segs[this.seg]! : null;
  }
  u8(off: number): number {
    const d = this.dv(off, 1);
    return d ? d.getUint8(this.data * 8 + off) : 0;
  }
  u16(off: number): number {
    const d = this.dv(off, 2);
    return d ? d.getUint16(this.data * 8 + off, true) : 0;
  }
  u32(off: number): number {
    const d = this.dv(off, 4);
    return d ? d.getUint32(this.data * 8 + off, true) : 0;
  }
  i32(off: number): number {
    const d = this.dv(off, 4);
    return d ? d.getInt32(this.data * 8 + off, true) : 0;
  }
  u64(off: number): bigint {
    const d = this.dv(off, 8);
    return d ? d.getBigUint64(this.data * 8 + off, true) : 0n;
  }
  bool(bit: number): boolean {
    return ((this.u8(bit >>> 3) >> (bit & 7)) & 1) === 1;
  }
  has(idx: number): boolean {
    return this.m !== null && idx < this.ptrCount && !isNull(this.m, this.seg, this.ptrs + idx);
  }
  private listPtr(idx: number): ListInfo | null {
    if (!this.has(idx)) return null;
    try {
      const r = resolve(this.m!, this.seg, this.ptrs + idx);
      return (r.lo & 3) === 1 ? listInfo(this.m!, r) : null;
    } catch {
      return null;
    }
  }
  /** Zero-copy view of a Data (or Text, including its NUL) field. */
  data_(idx: number): Uint8Array {
    const li = this.listPtr(idx);
    if (!li || li.es !== 2) return EMPTY;
    return this.m!.bytes[li.seg]!.subarray(li.at * 8, li.at * 8 + li.count);
  }
  /** Zero-copy UTF-8 bytes of a Text field (without the NUL). */
  textBytes(idx: number): Uint8Array {
    const b = this.data_(idx);
    return b.length && b[b.length - 1] === 0 ? b.subarray(0, b.length - 1) : EMPTY;
  }
  text(idx: number): string {
    return UTF8_LOOSE.decode(this.textBytes(idx));
  }
  struct(idx: number): Struct {
    if (!this.has(idx)) return EMPTY_STRUCT;
    try {
      const r = resolve(this.m!, this.seg, this.ptrs + idx);
      if ((r.lo & 3) !== 0) return EMPTY_STRUCT;
      const dw = r.hi & 0xffff, pc = r.hi >>> 16;
      if (!inBounds(this.m!, r.seg, r.at, dw + pc)) return EMPTY_STRUCT;
      return new Struct(this.m, r.seg, r.at, r.at + dw, dw, pc);
    } catch {
      return EMPTY_STRUCT;
    }
  }
  list(idx: number): List {
    const li = this.listPtr(idx);
    if (!li || (li.es !== 6 && li.es !== 7)) return EMPTY_LIST;
    return new List(this.m, li.seg, li.at, li.count, li.dw + li.pc, li.dw, li.pc);
  }
}

const EMPTY_STRUCT = new Struct(null, 0, 0, 0, 0, 0);

/** Zero-copy list view; element i is a struct (a pointer list is viewed as 1-pointer structs). */
export class List {
  readonly m: Message | null;
  readonly seg: number;
  readonly start: number;
  readonly length: number;
  readonly step: number;
  readonly dataWords: number;
  readonly ptrCount: number;
  constructor(m: Message | null, seg: number, start: number, length: number, step: number, dataWords: number, ptrCount: number) {
    this.m = m;
    this.seg = seg;
    this.start = start;
    this.length = length;
    this.step = step;
    this.dataWords = dataWords;
    this.ptrCount = ptrCount;
  }
  elem(i: number): Struct {
    if (i < 0 || i >= this.length) return EMPTY_STRUCT;
    const at = this.start + i * this.step;
    return new Struct(this.m, this.seg, at, at + this.dataWords, this.dataWords, this.ptrCount);
  }
  data(i: number): Uint8Array {
    return this.elem(i).data_(0);
  }
  text(i: number): string {
    return this.elem(i).text(0);
  }
}

const EMPTY_LIST = new List(null, 0, 0, 0, 0, 0, 0);

// ---- Frames -------------------------------------------------------------------------------

export function frameCheck(kind: number, lane: number, payloadLen: number): void {
  const info = MESSAGES.get(kind);
  if (!info) fail(Status.ERR_KIND);
  if (lane !== info.lane) fail(Status.ERR_LANE);
  if (payloadLen > MAX_FRAME_PAYLOAD) fail(Status.ERR_LIMIT);
  if (lane === Lane.l3Bulk && payloadLen > BULK_MAX_PAYLOAD) fail(Status.ERR_LIMIT);
}

/** Checks kind/lane/size, parses and validates a frame payload; returns the zero-copy message. */
export function decodeFrame(kind: number, lane: number, payload: Uint8Array): Message {
  frameCheck(kind, lane, payload.length);
  const m = Message.parse(payload);
  m.validate(MESSAGES.get(kind)!.desc);
  return m;
}

/** Same for a standard packed payload, unpacked into at most maxUnpacked bytes. */
export function decodeFramePacked(kind: number, lane: number, payload: Uint8Array, maxUnpacked = 1 << 18): Message {
  frameCheck(kind, lane, payload.length);
  const m = Message.parse(unpack(payload, maxUnpacked));
  m.validate(MESSAGES.get(kind)!.desc);
  return m;
}

// ---- Packing ------------------------------------------------------------------------------

export function pack(input: Uint8Array): Uint8Array {
  if (input.length % 8) fail(Status.ERR_ARG);
  const out = new Uint8Array(input.length + (input.length / 8) * 2 + 16);
  let o = 0;
  let i = 0;
  while (i < input.length) {
    const tagAt = o++;
    let tag = 0;
    for (let k = 0; k < 8; k++) {
      const b = input[i + k]!;
      if (b !== 0) {
        tag |= 1 << k;
        out[o++] = b;
      }
    }
    out[tagAt] = tag;
    i += 8;
    if (tag === 0) {
      let n = 0;
      while (n < 255 && i < input.length && isZeroWord(input, i)) {
        n++;
        i += 8;
      }
      out[o++] = n;
    } else if (tag === 0xff) {
      const start = i;
      let n = 0;
      while (n < 255 && i < input.length) {
        let zeros = 0;
        for (let k = 0; k < 8; k++) if (input[i + k] === 0) zeros++;
        if (zeros >= 2) break;
        n++;
        i += 8;
      }
      out[o++] = n;
      out.set(input.subarray(start, i), o);
      o += i - start;
    }
  }
  return out.slice(0, o);
}

function isZeroWord(b: Uint8Array, i: number): boolean {
  for (let k = 0; k < 8; k++) if (b[i + k] !== 0) return false;
  return true;
}

export function unpack(input: Uint8Array, maxLen = 1 << 18): Uint8Array {
  let out = new Uint8Array(Math.min(maxLen, Math.max(64, input.length * 2)));
  let o = 0;
  let i = 0;
  const need = (n: number): void => {
    if (o + n > maxLen) fail(Status.ERR_LIMIT);
    if (o + n > out.length) {
      const next = new Uint8Array(Math.min(maxLen, Math.max(out.length * 2, o + n)));
      next.set(out.subarray(0, o));
      out = next;
    }
  };
  while (i < input.length) {
    const tag = input[i++]!;
    need(8);
    for (let k = 0; k < 8; k++) {
      if ((tag >> k) & 1) {
        if (i >= input.length) fail(Status.ERR_PACKED);
        out[o++] = input[i++]!;
      } else {
        out[o++] = 0;
      }
    }
    if (tag === 0 || tag === 0xff) {
      if (i >= input.length) fail(Status.ERR_PACKED);
      const n = input[i++]! * 8;
      need(n);
      if (tag === 0) {
        out.fill(0, o, o + n);
      } else {
        if (input.length - i < n) fail(Status.ERR_PACKED);
        out.set(input.subarray(i, i + n), o);
        i += n;
      }
      o += n;
    }
  }
  return out.subarray(0, o);
}

// ---- Building -----------------------------------------------------------------------------

/** Single-segment builder over a growable arena (or a fixed caller buffer). */
export class Builder {
  private buf: Uint8Array;
  private dv: DataView;
  private readonly fixed: boolean;
  used = 8;

  constructor(buffer?: Uint8Array) {
    this.fixed = buffer !== undefined;
    this.buf = buffer ?? new Uint8Array(256);
    this.buf.fill(0, 0, 8);
    this.dv = new DataView(this.buf.buffer, this.buf.byteOffset, this.buf.byteLength);
  }

  /** Allocates zeroed words; returns their segment word index. */
  alloc(words: number): number {
    if (words > 0x1fffffff) fail(Status.ERR_BUFFER);
    const need = this.used + words * 8;
    if (need > this.buf.length) {
      if (this.fixed) fail(Status.ERR_BUFFER);
      let cap = this.buf.length * 2;
      while (cap < need) cap *= 2;
      const next = new Uint8Array(cap);
      next.set(this.buf.subarray(0, this.used));
      this.buf = next;
      this.dv = new DataView(next.buffer);
    }
    const at = (this.used - 8) / 8;
    this.buf.fill(0, this.used, need);
    this.used = need;
    return at;
  }

  view(): DataView {
    return this.dv;
  }
  bytes(): Uint8Array {
    return this.buf;
  }

  setPtr(at: number, target: number, hi: number, type: number): void {
    const off = target - at - 1;
    this.dv.setUint32(8 + at * 8, ((off << 2) | type) >>> 0, true);
    this.dv.setUint32(12 + at * 8, hi >>> 0, true);
  }

  root(dataWords: number, ptrCount: number): StructBuilder {
    if (this.used !== 8) fail(Status.ERR_ARG);
    this.alloc(1);
    return new StructBuilder(this, 0, 0, 0, 1).initStruct(0, dataWords, ptrCount);
  }

  /** Writes the segment table and validates the message as `kind`. Returns a view of the arena. */
  finish(kind: number): Uint8Array {
    const info = MESSAGES.get(kind);
    if (!info) fail(Status.ERR_KIND);
    if (this.used <= 8) fail(Status.ERR_ARG);
    this.dv.setUint32(0, 0, true);
    this.dv.setUint32(4, (this.used - 8) / 8, true);
    const out = this.buf.subarray(0, this.used);
    Message.parse(out).validate(info.desc);
    if (out.length > MAX_FRAME_PAYLOAD) fail(Status.ERR_LIMIT);
    if (info.lane === Lane.l3Bulk && out.length > BULK_MAX_PAYLOAD) fail(Status.ERR_LIMIT);
    return out;
  }
}

export class StructBuilder {
  readonly b: Builder;
  readonly data: number;
  readonly ptrs: number;
  readonly dataWords: number;
  readonly ptrCount: number;
  constructor(b: Builder, data: number, ptrs: number, dataWords: number, ptrCount: number) {
    this.b = b;
    this.data = data;
    this.ptrs = ptrs;
    this.dataWords = dataWords;
    this.ptrCount = ptrCount;
  }
  private off(off: number, n: number): number {
    if (off + n > this.dataWords * 8) fail(Status.ERR_ARG);
    return 8 + this.data * 8 + off;
  }
  setU8(off: number, v: number): void {
    this.b.view().setUint8(this.off(off, 1), v);
  }
  setU16(off: number, v: number): void {
    this.b.view().setUint16(this.off(off, 2), v, true);
  }
  setU32(off: number, v: number): void {
    this.b.view().setUint32(this.off(off, 4), v >>> 0, true);
  }
  setI32(off: number, v: number): void {
    this.b.view().setInt32(this.off(off, 4), v, true);
  }
  setU64(off: number, v: bigint): void {
    this.b.view().setBigUint64(this.off(off, 8), BigInt.asUintN(64, v), true);
  }
  setBool(bit: number, v: boolean): void {
    const at = this.off(bit >>> 3, 1);
    const dv = this.b.view();
    const mask = 1 << (bit & 7);
    dv.setUint8(at, v ? dv.getUint8(at) | mask : dv.getUint8(at) & ~mask);
  }
  private checkPtr(idx: number): void {
    if (idx >= this.ptrCount) fail(Status.ERR_ARG);
  }
  setData(idx: number, v: Uint8Array): void {
    this.blob(idx, v, false);
  }
  setText(idx: number, v: string | Uint8Array): void {
    this.blob(idx, typeof v === "string" ? UTF8_ENC.encode(v) : v, true);
  }
  private blob(idx: number, v: Uint8Array, text: boolean): void {
    this.checkPtr(idx);
    const n = v.length + (text ? 1 : 0);
    const at = this.b.alloc(Math.ceil(n / 8));
    this.b.bytes().set(v, 8 + at * 8);
    this.b.setPtr(this.ptrs + idx, at, n * 8 + 2, 1);
  }
  initStruct(idx: number, dataWords: number, ptrCount: number): StructBuilder {
    this.checkPtr(idx);
    const at = this.b.alloc(dataWords + ptrCount);
    this.b.setPtr(this.ptrs + idx, dataWords + ptrCount ? at : this.ptrs + idx, dataWords | (ptrCount << 16), 0);
    return new StructBuilder(this.b, at, at + dataWords, dataWords, ptrCount);
  }
  initStructList(idx: number, n: number, dataWords: number, ptrCount: number): ListBuilder {
    this.checkPtr(idx);
    const words = n * (dataWords + ptrCount);
    if (n > 0x1fffffff || words > 0x1fffffff) fail(Status.ERR_ARG);
    const at = this.b.alloc(words + 1);
    const dv = this.b.view();
    dv.setUint32(8 + at * 8, (n << 2) >>> 0, true);
    dv.setUint32(12 + at * 8, (dataWords | (ptrCount << 16)) >>> 0, true);
    this.b.setPtr(this.ptrs + idx, at, words * 8 + 7, 1);
    return new ListBuilder(this.b, at + 1, n, dataWords + ptrCount, dataWords, ptrCount);
  }
  initPtrList(idx: number, n: number): ListBuilder {
    this.checkPtr(idx);
    if (n > 0x1fffffff) fail(Status.ERR_ARG);
    const at = this.b.alloc(n);
    this.b.setPtr(this.ptrs + idx, at, n * 8 + 6, 1);
    return new ListBuilder(this.b, at, n, 1, 0, 1);
  }
}

export class ListBuilder {
  readonly b: Builder;
  readonly start: number;
  readonly length: number;
  readonly step: number;
  readonly dataWords: number;
  readonly ptrCount: number;
  constructor(b: Builder, start: number, length: number, step: number, dataWords: number, ptrCount: number) {
    this.b = b;
    this.start = start;
    this.length = length;
    this.step = step;
    this.dataWords = dataWords;
    this.ptrCount = ptrCount;
  }
  elem(i: number): StructBuilder {
    if (i < 0 || i >= this.length) fail(Status.ERR_ARG);
    const at = this.start + i * this.step;
    return new StructBuilder(this.b, at, at + this.dataWords, this.dataWords, this.ptrCount);
  }
  setData(i: number, v: Uint8Array): void {
    this.elem(i).setData(0, v);
  }
  setText(i: number, v: string | Uint8Array): void {
    this.elem(i).setText(0, v);
  }
}
'''


# ---------------------------------------------------------------------------------------------
# TypeScript

def ts_scalar_type(f):
    return {"bool": "boolean", "uint64": "bigint"}.get(f.kind, "number")


def ts_desc_name(s):
    return f"D_{s.name}"


def gen_ts(model, vecs):
    o = [f"""// Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py from
// proto/borg_proto_v2.capnp (file id {model.file_id}); do not edit.
//
// Zero-dependency, DataView-backed zero-copy readers and builders, standard packing, traversal
// and nesting limits, far pointers and UTF-8 validation. Runs in browsers, bun and node.

export const PROTO_VERSION = {model.version};
export const MAX_FRAME_PAYLOAD = {model.max_payload};
export const BULK_MAX_PAYLOAD = {model.bulk_max};
export const TRAVERSAL_LIMIT_WORDS = {model.traversal};
export const NESTING_LIMIT = {model.nesting};
"""]
    w = o.append
    w("export const Status = {")
    w("\n".join(f"  {n}: {v}," for n, v in STATUS))
    w("} as const;\n")
    for e in model.enums.values():
        w(f"/** {'Closed' if e.get('closed') else 'Open: readers keep unknown values'} enum. */")
        w(f"export const {e['name']} = {{")
        w("\n".join(f"  {v}: {i}," for i, v in enumerate(e["values"])))
        w("} as const;")
        w(f"export type {e['name']} = number;\n")
    w("export const Kind = {")
    w("\n".join(f"  {m.name}: {m.kind}," for m in model.messages))
    w("} as const;\n")
    w(TS_RT)
    w("""
/** Typed zero-copy list of structs. */
export class StructList<T> {
  readonly list: List;
  private readonly wrap: (s: Struct) => T;
  constructor(list: List, wrap: (s: Struct) => T) {
    this.list = list;
    this.wrap = wrap;
  }
  get length(): number {
    return this.list.length;
  }
  get(i: number): T {
    return this.wrap(this.list.elem(i));
  }
  *[Symbol.iterator](): Iterator<T> {
    for (let i = 0; i < this.list.length; i++) yield this.get(i);
  }
}

export class StructListBuilder<T> {
  readonly list: ListBuilder;
  private readonly wrap: (s: StructBuilder) => T;
  constructor(list: ListBuilder, wrap: (s: StructBuilder) => T) {
    this.list = list;
    this.wrap = wrap;
  }
  get length(): number {
    return this.list.length;
  }
  get(i: number): T {
    return this.wrap(this.list.elem(i));
  }
}
""")
    w("// ---- Schema descriptors -------------------------------------------------------------------\n")
    for s in model.structs.values():
        w(f"const {ts_desc_name(s)}: StructDesc = {{ name: \"{s.name}\", dataWords: {s.data_words}, ptrCount: {s.pointers}, "
          f"hasUnion: {'true' if s.disc_count else 'false'}, discOffset: {s.disc_offset}, fields: [] }};")
    for s in model.structs.values():
        fs = desc_fields(model, s)
        if not fs:
            continue
        w(f"{ts_desc_name(s)}.fields = [")
        for d in fs:
            sub = ts_desc_name(model.structs[d["sub"]]) if d["sub"] else "null"
            w(f"  {{ kind: {d['kind']}, flags: {d['flags']}, disc: {d['disc']}, slot: {d['slot']}, minLen: {d['min']}, "
              f"maxLen: {d['max']}, fixedLen: {d['fixed']}, maxCount: {d['count']}, enumCount: {d['enum_count']}, sub: {sub} }},")
        w("];")
    w("""
export interface MessageInfo {
  kind: number;
  name: string;
  lane: number;
  mutating: boolean;
  direction: number;
  desc: StructDesc;
}
""")
    w("export const MESSAGES: ReadonlyMap<number, MessageInfo> = new Map<number, MessageInfo>([")
    for m in model.messages:
        w(f"  [{m.kind}, {{ kind: {m.kind}, name: \"{m.name}\", lane: {m.lane}, mutating: {'true' if m.mutating else 'false'}, "
          f"direction: {m.direction}, desc: {ts_desc_name(m)} }}],")
    w("]);\n")
    for s in model.structs.values():
        w(gen_ts_struct(model, s))
    return "\n".join(o) + "\n"


def gen_ts_struct(model, s):
    o = []
    w = o.append
    N = s.name
    if s.union_fields:
        w(f"export const {N}Which = {{")
        w("\n".join(f"  {f.name}: {f.disc}," for f in s.union_fields))
        w("} as const;\n")
    w(f"/** {s.name}" + (f": kind {s.kind}, lane {model.lane_name(s)}{', mutating' if s.mutating else ''}." if s.kind else ".") + " */")
    w(f"export class {N} {{")
    w("  readonly _s: Struct;")
    w("  constructor(s: Struct) {\n    this._s = s;\n  }")
    if s.kind:
        w(f"  static root(m: Message): {N} {{\n    return new {N}(m.root());\n  }}")
        w(f"  static decode(lane: number, payload: Uint8Array): {N} {{\n    return new {N}(decodeFrame({s.kind}, lane, payload).root());\n  }}")
    if s.union_fields:
        w(f"  get which(): number {{\n    return this._s.u16({2 * s.disc_offset});\n  }}")
    b = []
    bw = b.append
    bw(f"export class {N}Builder {{")
    bw("  readonly _s: StructBuilder;")
    bw("  constructor(s: StructBuilder) {\n    this._s = s;\n  }")
    if s.kind:
        bw(f"  static initRoot(b: Builder): {N}Builder {{\n    return new {N}Builder(b.root({s.data_words}, {s.pointers}));\n  }}")
    for f in s.fields:
        P = f.pascal
        guard = f"this.which === {f.disc}" if f.disc is not None else None
        setdisc = f"    this._s.setU16({2 * s.disc_offset}, {f.disc});\n" if f.disc is not None else ""
        if not f.is_ptr:
            t = ts_scalar_type(f)
            d = f.default_bits
            if f.kind == "bool":
                expr = f"this._s.bool({f.offset})" + (" !== true" if f.default else "")
                setv = "!v" if f.default else "v"
                bw(f"  set{P}(v: boolean): this {{\n{setdisc}    this._s.setBool({f.offset}, {setv});\n    return this;\n  }}")
            elif f.kind == "uint64":
                expr = f"this._s.u64({f.byte_offset})" + (f" ^ {d}n" if d else "")
                bw(f"  set{P}(v: bigint): this {{\n{setdisc}    this._s.setU64({f.byte_offset}, v{f' ^ {d}n' if d else ''});\n    return this;\n  }}")
            elif f.kind == "int32":
                expr = f"this._s.i32({f.byte_offset})" + (f" ^ {f.default}" if d else "")
                bw(f"  set{P}(v: number): this {{\n{setdisc}    this._s.setI32({f.byte_offset}, v{f' ^ {f.default}' if d else ''});\n    return this;\n  }}")
            else:
                fn = {8: "u8", 16: "u16", 32: "u32"}[f.bits]
                Fn = fn.upper()
                expr = f"this._s.{fn}({f.byte_offset})" + ((f" ^ {d}) >>> 0" if f.bits == 32 else f" ^ {d}") if d else "")
                if d and f.bits == 32:
                    expr = "(" + expr
                bw(f"  set{P}(v: number): this {{\n{setdisc}    this._s.set{Fn}({f.byte_offset}, v{f' ^ {d}' if d else ''});\n    return this;\n  }}")
            if guard:
                dv = {"boolean": "false" if not f.default else "true", "bigint": f"{f.default}n"}.get(t, str(f.default))
                expr = f"{guard} ? {expr} : {dv}"
            w(f"  get {f.name}(): {t} {{\n    return {expr};\n  }}")
            continue
        idx = f.offset
        has = f"this._s.has({idx})" if not guard else f"{guard} && this._s.has({idx})"
        w(f"  get has{P}(): boolean {{\n    return {has};\n  }}")
        if f.kind == "text":
            w(f"  get {f.name}(): string {{\n    return {guard + ' ? ' if guard else ''}this._s.text({idx}){' : \"\"' if guard else ''};\n  }}")
            w(f"  get {f.name}Bytes(): Uint8Array {{\n    return {guard + ' ? ' if guard else ''}this._s.textBytes({idx}){' : new Uint8Array(0)' if guard else ''};\n  }}")
            bw(f"  set{P}(v: string | Uint8Array): this {{\n{setdisc}    this._s.setText({idx}, v);\n    return this;\n  }}")
        elif f.kind == "data":
            w(f"  get {f.name}(): Uint8Array {{\n    return {guard + ' ? ' if guard else ''}this._s.data_({idx}){' : new Uint8Array(0)' if guard else ''};\n  }}")
            bw(f"  set{P}(v: Uint8Array): this {{\n{setdisc}    this._s.setData({idx}, v);\n    return this;\n  }}")
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            w(f"  get {f.name}(): {S.name} {{\n    return new {S.name}({guard + ' ? ' if guard else ''}this._s.struct({idx}){' : new Struct(null, 0, 0, 0, 0, 0)' if guard else ''});\n  }}")
            bw(f"  init{P}(): {S.name}Builder {{\n{setdisc}    return new {S.name}Builder(this._s.initStruct({idx}, {S.data_words}, {S.pointers}));\n  }}")
        else:
            e = f.elem["kind"]
            if e == "struct":
                S = model.structs[f.elem["name"]]
                w(f"  get {f.name}(): StructList<{S.name}> {{\n    return new StructList(this._s.list({idx}), (s) => new {S.name}(s));\n  }}")
                bw(f"  init{P}(n: number): StructListBuilder<{S.name}Builder> {{\n{setdisc}    return new StructListBuilder(this._s.initStructList({idx}, n, {S.data_words}, {S.pointers}), (s) => new {S.name}Builder(s));\n  }}")
            else:
                w(f"  get {f.name}(): List {{\n    return this._s.list({idx});\n  }}")
                bw(f"  init{P}(n: number): ListBuilder {{\n{setdisc}    return this._s.initPtrList({idx}, n);\n  }}")
    w("}\n")
    bw("}\n")
    return "\n".join(o + b)


def ts_literal(f, v):
    if f.kind == "uint64":
        return f"{v}n"
    if f.kind == "bool":
        return "true" if v else "false"
    return str(v)


def ts_emit_build(model, st, var, val, w, ind, names):
    by = {f.name: f for f in st.fields}
    for name, v in val.items():
        f = by[name]
        P = f.pascal
        if not f.is_ptr:
            w(f"{ind}{var}.set{P}({ts_literal(f, v)});")
        elif f.kind == "text":
            w(f"{ind}{var}.set{P}({json.dumps(v, ensure_ascii=False)});")
        elif f.kind == "data":
            w(f"{ind}{var}.set{P}(hex(\"{v.hex()}\"));")
        elif f.kind == "struct":
            c = names("s")
            w(f"{ind}{{")
            w(f"{ind}  const {c} = {var}.init{P}();")
            ts_emit_build(model, model.structs[f.struct_name], c, v, w, ind + "  ", names)
            w(f"{ind}}}")
        else:
            e = f.elem["kind"]
            lv = names("l")
            w(f"{ind}{{")
            w(f"{ind}  const {lv} = {var}.init{P}({len(v)});")
            for i, x in enumerate(v):
                if e == "struct":
                    c = names("e")
                    w(f"{ind}  {{")
                    w(f"{ind}    const {c} = {lv}.get({i});")
                    ts_emit_build(model, model.structs[f.elem["name"]], c, x, w, ind + "    ", names)
                    w(f"{ind}  }}")
                elif e == "data":
                    w(f"{ind}  {lv}.setData({i}, hex(\"{x.hex()}\"));")
                else:
                    w(f"{ind}  {lv}.setText({i}, {json.dumps(x, ensure_ascii=False)});")
            w(f"{ind}}}")


def gen_ts_dump(model, s):
    o = [f"function dump{s.name}(r: P.{s.name}): string {{", "  const out: string[] = [];"]
    w = o.append
    if s.union_fields:
        w("  out.push(`\"which\":${r.which}`);")
        w("  switch (r.which) {")
        for f in s.union_fields:
            w(f"    case {f.disc}:")
            w(f"      out.push(`\"{f.name}\":` + {ts_dump_value(model, f, 'r.' + f.name, 'r.has' + f.pascal)});")
            w("      break;")
        w("  }")
    for f in s.fields:
        if f.disc is None:
            w(f"  out.push(`\"{f.name}\":` + {ts_dump_value(model, f, 'r.' + f.name, 'r.has' + f.pascal)});")
    w("  return \"{\" + out.join(\",\") + \"}\";")
    w("}")
    return "\n".join(o)


def ts_dump_value(model, f, expr, has):
    if not f.is_ptr:
        return f"String({expr})"
    if f.kind == "text":
        return f"({has} ? JSON.stringify({expr}) : \"null\")"
    if f.kind == "data":
        return f"({has} ? `\"${{toHex({expr})}}\"` : \"null\")"
    if f.kind == "struct":
        return f"({has} ? dump{f.struct_name}({expr}) : \"null\")"
    e = f.elem["kind"]
    if e == "struct":
        item = f"[...{expr}].map((x) => dump{f.elem['name']}(x))"
    elif e == "data":
        item = f"range({expr}.length).map((i) => `\"${{toHex({expr}.data(i))}}\"`)"
    else:
        item = f"range({expr}.length).map((i) => JSON.stringify({expr}.text(i)))"
    return f"({has} ? \"[\" + {item}.join(\",\") + \"]\" : \"null\")"


TS_TEST_RT = r"""
import { readFileSync } from "node:fs";
import * as P from "./borg_proto.ts";

declare const process: { argv: string[]; stdout: { write(s: string): boolean }; exitCode?: number };

function hex(s: string): Uint8Array {
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(2 * i, 2 * i + 2), 16);
  return out;
}
function toHex(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += x.toString(16).padStart(2, "0");
  return s;
}
function range(n: number): number[] {
  return Array.from({ length: n }, (_, i) => i);
}
function statusOf(e: unknown): string {
  if (e instanceof P.ProtoError) return P.statusName(e.status);
  throw e;
}
"""


def gen_ts_test(model, vecs):
    o = ["// Borg Protocol v2 TypeScript codec tests and interop harness. GENERATED by tools/gen_capnp.py.",
         "//   bun|node test_borg_proto.ts           self-test every vector",
         "//   bun|node test_borg_proto.ts encode    print `name kind hex packed_hex` per vector",
         "//   bun|node test_borg_proto.ts decode    read `kind lane packed hex` lines from stdin", TS_TEST_RT]
    w = o.append
    for s in model.structs.values():
        w(gen_ts_dump(model, s))
    w("\nfunction dumpKind(kind: number, m: P.Message): string {\n  switch (kind) {")
    for m in model.messages:
        w(f"    case {m.kind}:\n      return dump{m.name}(P.{m.name}.root(m));")
    w("  }\n  return \"null\";\n}\n")
    w("interface Vector {\n  name: string;\n  kind: number;\n  build: (b: P.Builder) => void;\n  json: string;\n}\n")
    w("const VECTORS: Vector[] = [")
    for v in vecs:
        st = model.structs[v["struct"]]
        w(f"  {{\n    name: \"{v['name']}\",\n    kind: {v['kind']},\n    build: (b: P.Builder): void => {{")
        w(f"      const r = P.{st.name}Builder.initRoot(b);")
        names = _Names()
        lines = []
        ts_emit_build(model, st, "r", v["value"], lines.append, "      ", names)
        o.extend(lines)
        w("    },")
        w(f"    json: {json.dumps(canonical(expected_json(model, st, v['value'])), ensure_ascii=False)},")
        w("  },")
    w("];")
    w(TS_TEST_MAIN)
    return "\n".join(o) + "\n"


TS_TEST_MAIN = r"""
function selfTest(): number {
  let checks = 0;
  let failures = 0;
  const check = (ok: boolean, msg: string): void => {
    checks++;
    if (!ok) {
      failures++;
      console.error("FAIL " + msg);
    }
  };
  for (const v of VECTORS) {
    const info = P.MESSAGES.get(v.kind)!;
    const b = new P.Builder();
    v.build(b);
    const msg = b.finish(v.kind);
    const m = P.decodeFrame(v.kind, info.lane, msg);
    const got = dumpKind(v.kind, m);
    check(got === v.json, `${v.name}: dump\n got  ${got}\n want ${v.json}`);
    const fixed = new P.Builder(new Uint8Array(1 << 17));
    v.build(fixed);
    check(toHex(fixed.finish(v.kind)) === toHex(msg), `${v.name}: fixed buffer`);
    let small = "OK";
    try {
      const sb = new P.Builder(new Uint8Array(64));
      v.build(sb);
      sb.finish(v.kind);
    } catch (e) {
      small = statusOf(e);
    }
    check(msg.length <= 64 ? small === "OK" : small === "ERR_BUFFER", `${v.name}: small buffer ${small}`);
    const packed = P.pack(msg);
    check(toHex(P.unpack(packed)) === toHex(msg), `${v.name}: unpack`);
    check(dumpKind(v.kind, P.decodeFramePacked(v.kind, info.lane, packed)) === v.json, `${v.name}: packed decode`);
    for (let cut = 0; cut < msg.length; cut += 1 + (cut >> 2)) {
      let rejected = false;
      try {
        P.decodeFrame(v.kind, info.lane, msg.subarray(0, cut));
      } catch (e) {
        rejected = statusOf(e) !== "OK";
      }
      check(rejected, `${v.name}: truncated at ${cut}`);
    }
    let lane = "OK";
    try {
      P.decodeFrame(v.kind, (info.lane + 1) & 3, msg);
    } catch (e) {
      lane = statusOf(e);
    }
    check(lane === "ERR_LANE", `${v.name}: lane`);
  }
  console.log(`TypeScript borg_proto: ${checks} checks, ${failures} failures`);
  return failures ? 1 : 0;
}

function encodeMode(): void {
  const lines: string[] = [];
  for (const v of VECTORS) {
    const b = new P.Builder();
    v.build(b);
    const msg = b.finish(v.kind);
    lines.push(`${v.name} ${v.kind} ${toHex(msg)} ${toHex(P.pack(msg))}`);
  }
  process.stdout.write(lines.join("\n") + "\n");
}

function decodeMode(): void {
  const out: string[] = [];
  for (const line of readFileSync(0, "utf8").split("\n")) {
    if (!line.trim()) continue;
    const [kind, lane, packed, h] = line.trim().split(/\s+/);
    try {
      const k = Number(kind);
      const bytes = hex(h ?? "");
      const m = packed === "1" ? P.decodeFramePacked(k, Number(lane), bytes) : P.decodeFrame(k, Number(lane), bytes);
      out.push("OK " + dumpKind(k, m));
    } catch (e) {
      out.push(statusOf(e));
    }
  }
  process.stdout.write(out.join("\n") + (out.length ? "\n" : ""));
}

const mode = process.argv[2];
if (mode === "encode") encodeMode();
else if (mode === "decode") decodeMode();
else process.exitCode = selfTest();
"""


# ---------------------------------------------------------------------------------------------
# Kotlin

KT_RT = r'''
class ProtoException(val status: Int) : Exception(Status.name(status))

private fun fail(status: Int): Nothing = throw ProtoException(status)

private const val MAX_SEGMENTS = 64
private val LE: ByteOrder = ByteOrder.LITTLE_ENDIAN

/** Zero-copy window [off, off + n) of b, little-endian, indexed from 0. */
private fun window(b: ByteBuffer, off: Int, n: Int): ByteBuffer {
    val d = b.duplicate()
    d.limit(off + n)
    d.position(off)
    return d.slice().order(LE)
}

internal val EMPTY_BYTES: ByteBuffer = ByteBuffer.allocate(0).asReadOnlyBuffer().order(LE)

/** A received message. Borrows the caller's bytes (read-only views); never copies segments. */
class Message private constructor(internal val segs: Array<ByteBuffer>) {
    var traversalLimitWords: Long = TRAVERSAL_LIMIT_WORDS.toLong()
    var nestingLimit: Int = NESTING_LIMIT

    internal fun words(seg: Int): Int = segs[seg].capacity() ushr 3
    internal fun lo32(seg: Int, idx: Int): Int = segs[seg].getInt(idx * 8)
    internal fun hi32(seg: Int, idx: Int): Int = segs[seg].getInt(idx * 8 + 4)
    internal fun isNull(seg: Int, idx: Int): Boolean = segs[seg].getLong(idx * 8) == 0L

    fun root(): StructReader = StructReader(this, 0, 0, 0, 0, 1).struct(0)

    /** Validates the whole reachable message against desc (bounds, limits, schema constraints). */
    fun validate(desc: StructDesc) {
        Walk(this).struct(0, 0, desc, 0)
    }

    companion object {
        /** Parses the standard segment table of buf[position, limit) (no copy). Throws ProtoException. */
        fun parse(buf: ByteBuffer): Message {
            val b = buf.asReadOnlyBuffer().slice().order(LE)
            val len = b.capacity()
            if (len < 8) fail(Status.ERR_TRUNCATED)
            val count = (b.getInt(0).toLong() and 0xFFFFFFFFL) + 1
            if (count > MAX_SEGMENTS) fail(Status.ERR_LIMIT)
            val n = count.toInt()
            val header = (4 * (n + 1) + 7) and 7.inv()
            if (len < header) fail(Status.ERR_TRUNCATED)
            var total = header.toLong()
            val segs = Array(n) { EMPTY_BYTES }
            for (i in 0 until n) {
                val bytes = (b.getInt(4 + 4 * i).toLong() and 0xFFFFFFFFL) * 8
                if (total + bytes > len) fail(Status.ERR_TRUNCATED)
                segs[i] = window(b, total.toInt(), bytes.toInt())
                total += bytes
            }
            if (total != len.toLong()) fail(Status.ERR_FORMAT)
            if (segs[0].capacity() == 0) fail(Status.ERR_BOUNDS)
            return Message(segs)
        }
    }
}

internal class Resolved(val seg: Int, val lo: Int, val hi: Int, val at: Int)

/** Resolves the pointer at (seg, idx), following far pointers. Throws ProtoException. */
internal fun resolve(m: Message, seg: Int, idx: Int): Resolved {
    val lo = m.lo32(seg, idx)
    val hi = m.hi32(seg, idx)
    if ((lo and 3) != 2) return Resolved(seg, lo, hi, idx + 1 + (lo shr 2))
    val sid = hi
    val pad = lo ushr 3
    if (sid < 0 || sid >= m.segs.size) fail(Status.ERR_BOUNDS)
    if ((lo and 4) == 0) {
        if (pad + 1 > m.words(sid)) fail(Status.ERR_BOUNDS)
        val qlo = m.lo32(sid, pad)
        if ((qlo and 3) == 2) fail(Status.ERR_FORMAT)
        return Resolved(sid, qlo, m.hi32(sid, pad), pad + 1 + (qlo shr 2))
    }
    if (pad + 2 > m.words(sid)) fail(Status.ERR_BOUNDS)
    val llo = m.lo32(sid, pad)
    val tlo = m.lo32(sid, pad + 1)
    if ((llo and 7) != 2 || (tlo and 3) == 2) fail(Status.ERR_FORMAT)
    val sid2 = m.hi32(sid, pad)
    if (sid2 < 0 || sid2 >= m.segs.size) fail(Status.ERR_BOUNDS)
    return Resolved(sid2, tlo, m.hi32(sid, pad + 1), llo ushr 3)
}

internal fun inBounds(m: Message, seg: Int, at: Int, words: Long): Boolean =
    at >= 0 && at <= m.words(seg) && words <= (m.words(seg) - at).toLong()

internal class ListInfo(val seg: Int, val at: Int, val count: Int, val words: Long, val es: Int, val dw: Int, val pc: Int)

private val ELEM_BITS = intArrayOf(0, 1, 8, 16, 32, 64)

internal fun listInfo(m: Message, r: Resolved): ListInfo {
    val es = r.hi and 7
    val count = r.hi ushr 3
    if (es == 7) {
        if (!inBounds(m, r.seg, r.at, count.toLong() + 1)) fail(Status.ERR_BOUNDS)
        val tlo = m.lo32(r.seg, r.at)
        val thi = m.hi32(r.seg, r.at)
        if ((tlo and 3) != 0) fail(Status.ERR_FORMAT)
        val words = count.toLong()
        val n = tlo ushr 2
        val dw = thi and 0xFFFF
        val pc = thi ushr 16
        if (n.toLong() * (dw + pc) > words) fail(Status.ERR_BOUNDS)
        return ListInfo(r.seg, r.at + 1, n, words, es, dw, pc)
    }
    val words = if (es == 6) count.toLong() else (count.toLong() * ELEM_BITS[es] + 63) / 64
    if (!inBounds(m, r.seg, r.at, words)) fail(Status.ERR_BOUNDS)
    return ListInfo(r.seg, r.at, count, words, es, 0, if (es == 6) 1 else 0)
}

/** Validator descriptor tables (generated). */
class FieldDesc(
    val kind: Int, val flags: Int, val disc: Int, val slot: Int, val minLen: Int, val maxLen: Int,
    val fixedLen: Int, val maxCount: Int, val enumCount: Int, val sub: StructDesc?,
)

class StructDesc(val name: String, val dataWords: Int, val ptrCount: Int, val hasUnion: Boolean, val discOffset: Int) {
    var fields: Array<FieldDesc> = emptyArray()
        internal set
}

private const val K_TEXT = 1
private const val K_DATA = 2
private const val K_STRUCT = 3
private const val K_LIST_STRUCT = 4
private const val K_LIST_DATA = 5
private const val K_LIST_TEXT = 6
private const val K_ENUM = 7
private const val F_OPTIONAL = 1
private const val F_UUID_V7 = 2

/** Strict UTF-8 check: rejects overlongs, surrogates, code points above U+10FFFF and truncation. */
private fun utf8Ok(b: ByteBuffer, off: Int, n: Int): Boolean {
    var i = 0
    while (i < n) {
        val c = b.get(off + i).toInt() and 0xFF
        if (c < 0x80) {
            i++
            continue
        }
        val k = when {
            (c and 0xE0) == 0xC0 -> 1
            (c and 0xF0) == 0xE0 -> 2
            (c and 0xF8) == 0xF0 -> 3
            else -> return false
        }
        var cp = c and (0x7F shr (k + 1))
        val min = when (k) {
            1 -> 0x80
            2 -> 0x800
            else -> 0x10000
        }
        if (n - i <= k) return false
        for (j in 1..k) {
            val x = b.get(off + i + j).toInt() and 0xFF
            if ((x and 0xC0) != 0x80) return false
            cp = (cp shl 6) or (x and 0x3F)
        }
        if (cp < min || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)) return false
        i += k + 1
    }
    return true
}

/** UTF-8 encoder matching WHATWG TextEncoder: unpaired surrogates become U+FFFD. */
internal fun utf8Encode(s: String): ByteArray {
    val out = ByteArray(s.length * 3)
    var o = 0
    var i = 0
    while (i < s.length) {
        var c = s[i++].code
        if (c >= 0xD800 && c <= 0xDFFF) {
            c = if (c <= 0xDBFF && i < s.length && s[i].code >= 0xDC00 && s[i].code <= 0xDFFF) {
                0x10000 + ((c - 0xD800) shl 10) + (s[i++].code - 0xDC00)
            } else {
                0xFFFD
            }
        }
        if (c < 0x80) {
            out[o++] = c.toByte()
        } else if (c < 0x800) {
            out[o++] = (0xC0 or (c shr 6)).toByte()
            out[o++] = (0x80 or (c and 0x3F)).toByte()
        } else if (c < 0x10000) {
            out[o++] = (0xE0 or (c shr 12)).toByte()
            out[o++] = (0x80 or ((c shr 6) and 0x3F)).toByte()
            out[o++] = (0x80 or (c and 0x3F)).toByte()
        } else {
            out[o++] = (0xF0 or (c shr 18)).toByte()
            out[o++] = (0x80 or ((c shr 12) and 0x3F)).toByte()
            out[o++] = (0x80 or ((c shr 6) and 0x3F)).toByte()
            out[o++] = (0x80 or (c and 0x3F)).toByte()
        }
    }
    return out.copyOf(o)
}

private class Walk(val m: Message) {
    var left: Long = m.traversalLimitWords

    fun spend(words: Long) {
        if (words > left) fail(Status.ERR_TRAVERSAL)
        left -= words
    }

    fun any(seg: Int, idx: Int, depth: Int) {
        if (m.isNull(seg, idx)) return
        if (depth >= m.nestingLimit) fail(Status.ERR_NESTING)
        val r = resolve(m, seg, idx)
        val type = r.lo and 3
        if (type == 0) {
            val dw = r.hi and 0xFFFF
            val pc = r.hi ushr 16
            if (!inBounds(m, r.seg, r.at, (dw + pc).toLong())) fail(Status.ERR_BOUNDS)
            spend((dw + pc).toLong())
            for (i in 0 until pc) any(r.seg, r.at + dw + i, depth + 1)
            return
        }
        if (type != 1) fail(Status.ERR_FORMAT)
        val li = listInfo(m, r)
        val per = li.dw + li.pc
        spend(if (li.es == 7) li.words + 1 + (if (per != 0) 0L else li.count.toLong()) else if (li.es == 0) li.count.toLong() else li.words)
        if (li.es < 6) return
        for (i in 0 until li.count) {
            for (p in 0 until li.pc) any(li.seg, li.at + i * per + li.dw + p, depth + 1)
        }
    }

    fun blob(seg: Int, idx: Int, f: FieldDesc, text: Boolean, depth: Int) {
        if (m.isNull(seg, idx)) {
            if ((f.flags and F_OPTIONAL) != 0) return
            if (f.minLen != 0 || f.fixedLen != 0 || (f.flags and F_UUID_V7) != 0) fail(Status.ERR_VALUE)
            return
        }
        if (depth >= m.nestingLimit) fail(Status.ERR_NESTING)
        val r = resolve(m, seg, idx)
        if ((r.lo and 3) != 1 || (r.hi and 7) != 2) fail(Status.ERR_FORMAT)
        val li = listInfo(m, r)
        spend(li.words)
        val b = m.segs[li.seg]
        val off = li.at * 8
        var n = li.count
        if (text) {
            if (n == 0 || b.get(off + n - 1).toInt() != 0) fail(Status.ERR_FORMAT)
            n -= 1
        }
        checkBlob(f, b, off, n, text)
    }

    fun struct(seg: Int, idx: Int, d: StructDesc, depth: Int) {
        if (m.isNull(seg, idx)) {
            body(0, 0, 0, 0, d, depth)
            return
        }
        if (depth >= m.nestingLimit) fail(Status.ERR_NESTING)
        val r = resolve(m, seg, idx)
        if ((r.lo and 3) != 0) fail(Status.ERR_FORMAT)
        val dw = r.hi and 0xFFFF
        val pc = r.hi ushr 16
        if (!inBounds(m, r.seg, r.at, (dw + pc).toLong())) fail(Status.ERR_BOUNDS)
        spend((dw + pc).toLong())
        body(r.seg, r.at, dw, pc, d, depth + 1)
    }

    fun list(seg: Int, idx: Int, f: FieldDesc, depth: Int) {
        if (m.isNull(seg, idx)) return
        if (depth >= m.nestingLimit) fail(Status.ERR_NESTING)
        val r = resolve(m, seg, idx)
        if ((r.lo and 3) != 1) fail(Status.ERR_FORMAT)
        val es = r.hi and 7
        if (es != (if (f.kind == K_LIST_STRUCT) 7 else 6)) fail(Status.ERR_FORMAT)
        val li = listInfo(m, r)
        if (li.count > f.maxCount) fail(Status.ERR_LIMIT)
        val per = li.dw + li.pc
        spend(if (es == 7) li.words + 1 + (if (per != 0) 0L else li.count.toLong()) else li.words)
        for (i in 0 until li.count) {
            val at = li.at + i * per
            if (f.kind == K_LIST_STRUCT) body(li.seg, at, li.dw, li.pc, f.sub!!, depth + 1)
            else blob(li.seg, at, f, f.kind == K_LIST_TEXT, depth + 1)
        }
    }

    fun body(seg: Int, data: Int, dw: Int, pc: Int, d: StructDesc, depth: Int) {
        val s = StructReader(m, seg, data, data + dw, dw, pc)
        val which = if (d.hasUnion) s.u16(2 * d.discOffset) else 0xFFFF
        var claimed = 0L
        for (f in d.fields) {
            if (f.disc != 0xFFFF && f.disc != which) continue
            if (f.kind == K_ENUM) {
                if (s.u16(2 * f.slot) >= f.enumCount) fail(Status.ERR_VALUE)
                continue
            }
            if (f.slot >= pc) {
                if (f.kind == K_TEXT || f.kind == K_DATA) {
                    if ((f.flags and F_OPTIONAL) == 0 && (f.minLen != 0 || f.fixedLen != 0 || (f.flags and F_UUID_V7) != 0)) {
                        fail(Status.ERR_VALUE)
                    }
                } else if (f.kind == K_STRUCT) {
                    body(0, 0, 0, 0, f.sub!!, depth)
                }
                continue
            }
            claimed = claimed or (1L shl f.slot)
            val at = data + dw + f.slot
            when (f.kind) {
                K_TEXT -> blob(seg, at, f, true, depth)
                K_DATA -> blob(seg, at, f, false, depth)
                K_STRUCT -> struct(seg, at, f.sub!!, depth)
                else -> list(seg, at, f, depth)
            }
        }
        for (i in 0 until pc) {
            if (i >= 64 || (claimed and (1L shl i)) == 0L) any(seg, data + dw + i, depth)
        }
    }
}

private fun checkBlob(f: FieldDesc, b: ByteBuffer, off: Int, n: Int, text: Boolean) {
    if (f.maxLen != 0 && n > f.maxLen) fail(Status.ERR_LIMIT)
    if (n < f.minLen || (f.fixedLen != 0 && n != f.fixedLen)) fail(Status.ERR_VALUE)
    if ((f.flags and F_UUID_V7) != 0 &&
        (n != 16 || ((b.get(off + 6).toInt() and 0xFF) shr 4) != 7 || (b.get(off + 8).toInt() and 0xC0) != 0x80)
    ) {
        fail(Status.ERR_VALUE)
    }
    if (text && !utf8Ok(b, off, n)) fail(Status.ERR_UTF8)
}

/**
 * Zero-copy struct view. Accessors are bounds-checked and return defaults on malformed input.
 * UInt32 values are returned as non-negative Long; UInt64 values as Long holding the same 64 bits
 * (use java.lang.Long.toUnsignedString / compareUnsigned for unsigned semantics).
 */
class StructReader internal constructor(
    internal val m: Message?,
    internal val seg: Int,
    internal val data: Int,
    internal val ptrs: Int,
    val dataWords: Int,
    val ptrCount: Int,
) {
    private fun at(off: Int, n: Int): Int = if (m != null && off + n <= dataWords * 8) data * 8 + off else -1

    fun u8(off: Int): Int {
        val i = at(off, 1)
        return if (i < 0) 0 else m!!.segs[seg].get(i).toInt() and 0xFF
    }
    fun u16(off: Int): Int {
        val i = at(off, 2)
        return if (i < 0) 0 else m!!.segs[seg].getShort(i).toInt() and 0xFFFF
    }
    fun u32(off: Int): Long {
        val i = at(off, 4)
        return if (i < 0) 0L else m!!.segs[seg].getInt(i).toLong() and 0xFFFFFFFFL
    }
    fun i32(off: Int): Int {
        val i = at(off, 4)
        return if (i < 0) 0 else m!!.segs[seg].getInt(i)
    }
    fun u64(off: Int): Long {
        val i = at(off, 8)
        return if (i < 0) 0L else m!!.segs[seg].getLong(i)
    }
    fun bool(bit: Int): Boolean = ((u8(bit ushr 3) shr (bit and 7)) and 1) == 1

    fun has(idx: Int): Boolean {
        val mm = m ?: return false
        return idx < ptrCount && !mm.isNull(seg, ptrs + idx)
    }

    private fun listPtr(idx: Int): ListInfo? {
        if (!has(idx)) return null
        val mm = m!!
        return try {
            val r = resolve(mm, seg, ptrs + idx)
            if ((r.lo and 3) == 1) listInfo(mm, r) else null
        } catch (e: ProtoException) {
            null
        }
    }

    /** Zero-copy read-only view of a Data (or Text, including its NUL) field. */
    fun data(idx: Int): ByteBuffer {
        val li = listPtr(idx)
        if (li == null || li.es != 2) return EMPTY_BYTES
        return window(m!!.segs[li.seg], li.at * 8, li.count)
    }

    /** Zero-copy UTF-8 bytes of a Text field (without the NUL). */
    fun textBytes(idx: Int): ByteBuffer {
        val b = data(idx)
        val n = b.capacity()
        return if (n != 0 && b.get(n - 1).toInt() == 0) window(b, 0, n - 1) else EMPTY_BYTES
    }

    fun text(idx: Int): String = StandardCharsets.UTF_8.decode(textBytes(idx)).toString()

    fun struct(idx: Int): StructReader {
        if (!has(idx)) return EMPTY_STRUCT
        val mm = m!!
        return try {
            val r = resolve(mm, seg, ptrs + idx)
            if ((r.lo and 3) != 0) return EMPTY_STRUCT
            val dw = r.hi and 0xFFFF
            val pc = r.hi ushr 16
            if (!inBounds(mm, r.seg, r.at, (dw + pc).toLong())) return EMPTY_STRUCT
            StructReader(mm, r.seg, r.at, r.at + dw, dw, pc)
        } catch (e: ProtoException) {
            EMPTY_STRUCT
        }
    }

    fun list(idx: Int): ListReader {
        val li = listPtr(idx)
        if (li == null || (li.es != 6 && li.es != 7)) return EMPTY_LIST
        return ListReader(m, li.seg, li.at, li.count, li.dw + li.pc, li.dw, li.pc)
    }
}

internal val EMPTY_STRUCT = StructReader(null, 0, 0, 0, 0, 0)

/** Zero-copy list view; element i is a struct (a pointer list is viewed as 1-pointer structs). */
class ListReader internal constructor(
    internal val m: Message?,
    internal val seg: Int,
    internal val start: Int,
    val size: Int,
    internal val step: Int,
    internal val dataWords: Int,
    internal val ptrCount: Int,
) {
    fun elem(i: Int): StructReader {
        if (i < 0 || i >= size) return EMPTY_STRUCT
        val at = start + i * step
        return StructReader(m, seg, at, at + dataWords, dataWords, ptrCount)
    }
    fun data(i: Int): ByteBuffer = elem(i).data(0)
    fun textBytes(i: Int): ByteBuffer = elem(i).textBytes(0)
    fun text(i: Int): String = elem(i).text(0)
}

internal val EMPTY_LIST = ListReader(null, 0, 0, 0, 0, 0, 0)

/** Typed zero-copy list of structs. */
class StructList<T>(val list: ListReader, private val wrap: (StructReader) -> T) : AbstractList<T>() {
    override val size: Int get() = list.size
    override fun get(index: Int): T = wrap(list.elem(index))
}

/** Zero-copy List(Data): each element is a read-only view. */
class DataList(val list: ListReader) : AbstractList<ByteBuffer>() {
    override val size: Int get() = list.size
    override fun get(index: Int): ByteBuffer = list.data(index)
}

/** List(Text): elements decoded on access; textBytes(i) is the zero-copy form. */
class TextList(val list: ListReader) : AbstractList<String>() {
    override val size: Int get() = list.size
    override fun get(index: Int): String = list.text(index)
    fun textBytes(index: Int): ByteBuffer = list.textBytes(index)
}

// ---- Frames -------------------------------------------------------------------------------

fun frameCheck(kind: Int, lane: Int, payloadLen: Int) {
    val info = MESSAGES[kind] ?: fail(Status.ERR_KIND)
    if (lane != info.lane) fail(Status.ERR_LANE)
    if (payloadLen > MAX_FRAME_PAYLOAD) fail(Status.ERR_LIMIT)
    if (lane == Lane.L3_BULK.raw && payloadLen > BULK_MAX_PAYLOAD) fail(Status.ERR_LIMIT)
}

/** Checks kind/lane/size, parses and validates payload[position, limit); returns the zero-copy message. */
fun decodeFrame(kind: Int, lane: Int, payload: ByteBuffer): Message {
    frameCheck(kind, lane, payload.remaining())
    val m = Message.parse(payload)
    m.validate(MESSAGES[kind]!!.desc)
    return m
}

/** Same for a standard packed payload, unpacked into at most maxUnpacked bytes. */
fun decodeFramePacked(kind: Int, lane: Int, payload: ByteBuffer, maxUnpacked: Int = 1 shl 18): Message {
    frameCheck(kind, lane, payload.remaining())
    val m = Message.parse(unpack(payload, maxUnpacked))
    m.validate(MESSAGES[kind]!!.desc)
    return m
}

// ---- Packing ------------------------------------------------------------------------------

/** Standard Cap'n Proto packing of input[position, limit) (length must be a multiple of 8). */
fun pack(input: ByteBuffer): ByteArray {
    val base = input.position()
    val len = input.remaining()
    if (len % 8 != 0) fail(Status.ERR_ARG)
    val out = ByteArray(len + (len / 8) * 2 + 16)
    var o = 0
    var i = 0
    while (i < len) {
        val tagAt = o++
        var tag = 0
        for (k in 0 until 8) {
            val b = input.get(base + i + k)
            if (b.toInt() != 0) {
                tag = tag or (1 shl k)
                out[o++] = b
            }
        }
        out[tagAt] = tag.toByte()
        i += 8
        if (tag == 0) {
            var n = 0
            while (n < 255 && i < len && input.getLong(base + i) == 0L) {
                n++
                i += 8
            }
            out[o++] = n.toByte()
        } else if (tag == 0xFF) {
            val start = i
            var n = 0
            while (n < 255 && i < len) {
                var zeros = 0
                for (k in 0 until 8) if (input.get(base + i + k).toInt() == 0) zeros++
                if (zeros >= 2) break
                n++
                i += 8
            }
            out[o++] = n.toByte()
            for (k in start until i) out[o++] = input.get(base + k)
        }
    }
    return out.copyOf(o)
}

/** Standard unpacking of input[position, limit) into at most maxLen bytes (little-endian view). */
fun unpack(input: ByteBuffer, maxLen: Int = 1 shl 18): ByteBuffer {
    val base = input.position()
    val len = input.remaining()
    var out = ByteArray(minOf(maxLen.toLong(), maxOf(64L, len * 2L)).toInt())
    var o = 0
    var i = 0
    fun need(n: Int) {
        if (o.toLong() + n > maxLen) fail(Status.ERR_LIMIT)
        if (o + n > out.size) out = out.copyOf(minOf(maxLen.toLong(), maxOf(out.size * 2L, (o + n).toLong())).toInt())
    }
    while (i < len) {
        val tag = input.get(base + i++).toInt() and 0xFF
        need(8)
        for (k in 0 until 8) {
            if (((tag shr k) and 1) != 0) {
                if (i >= len) fail(Status.ERR_PACKED)
                out[o++] = input.get(base + i++)
            } else {
                out[o++] = 0
            }
        }
        if (tag == 0 || tag == 0xFF) {
            if (i >= len) fail(Status.ERR_PACKED)
            val n = (input.get(base + i++).toInt() and 0xFF) * 8
            need(n)
            if (tag == 0) {
                java.util.Arrays.fill(out, o, o + n, 0.toByte())
            } else {
                if (len - i < n) fail(Status.ERR_PACKED)
                val d = input.duplicate()
                d.position(base + i)
                d.get(out, o, n)
                i += n
            }
            o += n
        }
    }
    return ByteBuffer.wrap(out, 0, o).slice().order(LE)
}

// ---- Building -----------------------------------------------------------------------------

/** Single-segment builder over a growable arena (or a fixed caller buffer). */
class Builder(buffer: ByteArray? = null) {
    private val fixed = buffer != null
    internal var buf: ByteArray = buffer ?: ByteArray(256)
    internal var bb: ByteBuffer = ByteBuffer.wrap(buf).order(LE)
    var used: Int = 8
        private set

    init {
        java.util.Arrays.fill(buf, 0, minOf(8, buf.size), 0.toByte())
    }

    /** Allocates zeroed words; returns their segment word index. */
    internal fun alloc(words: Long): Int {
        if (words < 0 || words > 0x1FFFFFFF) fail(Status.ERR_BUFFER)
        val need = used + words * 8
        if (need > buf.size) {
            if (fixed || need > Int.MAX_VALUE - 8) fail(Status.ERR_BUFFER)
            var cap = buf.size.toLong() * 2
            while (cap < need) cap *= 2
            buf = buf.copyOf(minOf(cap, (Int.MAX_VALUE - 8).toLong()).toInt())
            bb = ByteBuffer.wrap(buf).order(LE)
        }
        val at = (used - 8) / 8
        java.util.Arrays.fill(buf, used, need.toInt(), 0.toByte())
        used = need.toInt()
        return at
    }

    internal fun setPtr(at: Int, target: Int, hi: Int, type: Int) {
        val off = target - at - 1
        bb.putInt(8 + at * 8, (off shl 2) or type)
        bb.putInt(12 + at * 8, hi)
    }

    fun root(dataWords: Int, ptrCount: Int): StructBuilder {
        if (used != 8) fail(Status.ERR_ARG)
        alloc(1)
        return StructBuilder(this, 0, 0, 0, 1).initStruct(0, dataWords, ptrCount)
    }

    /** Writes the segment table and validates the message as kind. Returns a view of the arena. */
    fun finish(kind: Int): ByteBuffer {
        val info = MESSAGES[kind] ?: fail(Status.ERR_KIND)
        if (used <= 8) fail(Status.ERR_ARG)
        bb.putInt(0, 0)
        bb.putInt(4, (used - 8) / 8)
        val out = ByteBuffer.wrap(buf, 0, used).slice().order(LE)
        Message.parse(out).validate(info.desc)
        if (used > MAX_FRAME_PAYLOAD) fail(Status.ERR_LIMIT)
        if (info.lane == Lane.L3_BULK.raw && used > BULK_MAX_PAYLOAD) fail(Status.ERR_LIMIT)
        return out
    }
}

class StructBuilder internal constructor(
    val b: Builder,
    internal val data: Int,
    internal val ptrs: Int,
    val dataWords: Int,
    val ptrCount: Int,
) {
    private fun at(off: Int, n: Int): Int {
        if (off < 0 || off + n > dataWords * 8) fail(Status.ERR_ARG)
        return 8 + data * 8 + off
    }
    fun setU8(off: Int, v: Int) {
        b.bb.put(at(off, 1), v.toByte())
    }
    fun setU16(off: Int, v: Int) {
        b.bb.putShort(at(off, 2), v.toShort())
    }
    fun setU32(off: Int, v: Long) {
        b.bb.putInt(at(off, 4), v.toInt())
    }
    fun setI32(off: Int, v: Int) {
        b.bb.putInt(at(off, 4), v)
    }
    fun setU64(off: Int, v: Long) {
        b.bb.putLong(at(off, 8), v)
    }
    fun setBool(bit: Int, v: Boolean) {
        val i = at(bit ushr 3, 1)
        val cur = b.bb.get(i).toInt()
        val mask = 1 shl (bit and 7)
        b.bb.put(i, (if (v) cur or mask else cur and mask.inv()).toByte())
    }
    private fun checkPtr(idx: Int) {
        if (idx < 0 || idx >= ptrCount) fail(Status.ERR_ARG)
    }
    fun setData(idx: Int, v: ByteArray) = blob(idx, ByteBuffer.wrap(v), false)
    fun setData(idx: Int, v: ByteBuffer) = blob(idx, v, false)
    fun setText(idx: Int, v: String) = blob(idx, ByteBuffer.wrap(utf8Encode(v)), true)
    fun setText(idx: Int, v: ByteArray) = blob(idx, ByteBuffer.wrap(v), true)

    /** Copies v[position, limit) without moving its position. */
    private fun blob(idx: Int, v: ByteBuffer, text: Boolean) {
        checkPtr(idx)
        val len = v.remaining()
        val n = len + (if (text) 1 else 0)
        val at = b.alloc((n + 7L) / 8)
        v.duplicate().get(b.buf, 8 + at * 8, len)
        b.setPtr(ptrs + idx, at, n * 8 + 2, 1)
    }
    fun initStruct(idx: Int, dataWords: Int, ptrCount: Int): StructBuilder {
        checkPtr(idx)
        val at = b.alloc((dataWords + ptrCount).toLong())
        b.setPtr(ptrs + idx, if (dataWords + ptrCount != 0) at else ptrs + idx, dataWords or (ptrCount shl 16), 0)
        return StructBuilder(b, at, at + dataWords, dataWords, ptrCount)
    }
    fun initStructList(idx: Int, n: Int, dataWords: Int, ptrCount: Int): ListBuilder {
        checkPtr(idx)
        val words = n.toLong() * (dataWords + ptrCount)
        if (n < 0 || n > 0x1FFFFFFF || words > 0x1FFFFFFF) fail(Status.ERR_ARG)
        val at = b.alloc(words + 1)
        b.bb.putInt(8 + at * 8, n shl 2)
        b.bb.putInt(12 + at * 8, dataWords or (ptrCount shl 16))
        b.setPtr(ptrs + idx, at, (words * 8 + 7).toInt(), 1)
        return ListBuilder(b, at + 1, n, dataWords + ptrCount, dataWords, ptrCount)
    }
    fun initPtrList(idx: Int, n: Int): ListBuilder {
        checkPtr(idx)
        if (n < 0 || n > 0x1FFFFFFF) fail(Status.ERR_ARG)
        val at = b.alloc(n.toLong())
        b.setPtr(ptrs + idx, at, n * 8 + 6, 1)
        return ListBuilder(b, at, n, 1, 0, 1)
    }
}

class ListBuilder internal constructor(
    val b: Builder,
    internal val start: Int,
    val size: Int,
    internal val step: Int,
    internal val dataWords: Int,
    internal val ptrCount: Int,
) {
    fun elem(i: Int): StructBuilder {
        if (i < 0 || i >= size) fail(Status.ERR_ARG)
        val at = start + i * step
        return StructBuilder(b, at, at + dataWords, dataWords, ptrCount)
    }
    fun setData(i: Int, v: ByteArray) = elem(i).setData(0, v)
    fun setData(i: Int, v: ByteBuffer) = elem(i).setData(0, v)
    fun setText(i: Int, v: String) = elem(i).setText(0, v)
    fun setText(i: Int, v: ByteArray) = elem(i).setText(0, v)
}

class StructListBuilder<T>(val list: ListBuilder, private val wrap: (StructBuilder) -> T) {
    val size: Int get() = list.size
    operator fun get(i: Int): T = wrap(list.elem(i))
}
'''


# ---------------------------------------------------------------------------------------------
# Kotlin (JVM/Android)

KT_RUNTIME_NAMES = {"ProtoException", "Message", "Resolved", "ListInfo", "FieldDesc", "StructDesc", "Walk",
                    "StructReader", "ListReader", "StructList", "DataList", "TextList", "Builder", "StructBuilder",
                    "ListBuilder", "StructListBuilder", "MessageInfo", "Status", "Kind", "Desc"}
KT_TYPE = {"bool": "Boolean", "uint8": "Int", "uint16": "Int", "uint32": "Long", "uint64": "Long", "int32": "Int"}


def kt_int(v):
    return "Int.MIN_VALUE" if v == -2 ** 31 else (f"({v})" if v < 0 else str(v))


def kt_long(v):
    v = v - 2 ** 64 if v >= 2 ** 63 else v
    return "Long.MIN_VALUE" if v == -2 ** 63 else (f"({v}L)" if v < 0 else f"{v}L")


def kt_closed(model, name):
    return bool(model.enums[name].get("closed"))


def gen_kotlin(model, vecs):
    names = [s.name for s in model.structs.values()] + list(model.enums)
    clash = KT_RUNTIME_NAMES.intersection(names) | {n + "Builder" for n in names}.intersection(names)
    if clash:
        raise SchemaError(f"Kotlin name clash: {sorted(clash)}")
    if any(s.pointers > 64 for s in model.structs.values()):
        raise SchemaError("Kotlin validator tracks at most 64 pointer slots per struct")
    o = [f"""// Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py from
// proto/borg_proto_v2.capnp (file id {model.file_id}); do not edit.
//
// Zero-dependency (java.nio + Kotlin stdlib) zero-copy readers over ByteBuffer, single-segment
// builders, standard packing, traversal and nesting limits, far pointers and UTF-8 validation.
// UInt8/UInt16 map to Int, UInt32 to non-negative Long, Int32 to Int, UInt64 to Long holding the
// same 64 bits (unsigned semantics: java.lang.Long.toUnsignedString / compareUnsigned).
@file:Suppress("unused", "MemberVisibilityCanBePrivate", "ObjectPropertyName", "PropertyName", "FunctionName")

package borg.proto

import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.charset.StandardCharsets

const val PROTO_VERSION: Int = {model.version}
const val MAX_FRAME_PAYLOAD: Int = {model.max_payload}
const val BULK_MAX_PAYLOAD: Int = {model.bulk_max}
const val TRAVERSAL_LIMIT_WORDS: Int = {model.traversal}
const val NESTING_LIMIT: Int = {model.nesting}
"""]
    w = o.append
    w("object Status {")
    for n, v in STATUS:
        w(f"    const val {n}: Int = {v}")
    w("")
    w("    fun name(status: Int): String = when (status) {")
    for n, _ in STATUS:
        w(f"        {n} -> \"{n}\"")
    w("        else -> \"ERR_UNKNOWN\"")
    w("    }")
    w("}\n")
    for e in model.enums.values():
        E = e["name"]
        vals = [(upper(v), i) for i, v in enumerate(e["values"])]
        if len({n for n, _ in vals}) != len(vals):
            raise SchemaError(f"{E}: enumerant names collide in Kotlin")
        if e.get("closed"):
            w("/** Closed enum: the validator rejects unknown values. */")
            w(f"enum class {E}(val raw: Int) {{")
            w(",\n".join(f"    {n}({i})" for n, i in vals) + ";\n")
            w("    companion object {")
            w(f"        fun of(raw: Int): {E}? = when (raw) {{")
            for n, i in vals:
                w(f"            {i} -> {n}")
            w("            else -> null")
            w("        }")
            w("    }")
            w("}\n")
        else:
            w("/** Open enum: readers keep unknown raw values. */")
            w("@JvmInline")
            w(f"value class {E}(val raw: Int) {{")
            w("    companion object {")
            for n, i in vals:
                w(f"        val {n}: {E} = {E}({i})")
            w("    }")
            w("}\n")
    w("object Kind {")
    for m in model.messages:
        w(f"    const val {m.upper}: Int = {m.kind}")
    w("}")
    w(KT_RT)
    w("// ---- Schema descriptors -------------------------------------------------------------------\n")
    w("object Desc {")
    for s in model.structs.values():
        w(f"    val D_{s.name}: StructDesc = StructDesc(\"{s.name}\", {s.data_words}, {s.pointers}, "
          f"{'true' if s.disc_count else 'false'}, {s.disc_offset})")
    w("")
    w("    init {")
    for s in model.structs.values():
        fs = desc_fields(model, s)
        if not fs:
            continue
        w(f"        D_{s.name}.fields = arrayOf(")
        for d in fs:
            sub = f"D_{d['sub']}" if d["sub"] else "null"
            w(f"            FieldDesc({d['kind']}, {d['flags']}, {d['disc']}, {d['slot']}, {d['min']}, {d['max']}, "
              f"{d['fixed']}, {d['count']}, {d['enum_count']}, {sub}),")
        w("        )")
    w("    }")
    w("}\n")
    w("class MessageInfo(val kind: Int, val name: String, val lane: Int, val mutating: Boolean, val direction: Int, "
      "val desc: StructDesc)\n")
    w("val MESSAGES: Map<Int, MessageInfo> = linkedMapOf(")
    for m in model.messages:
        w(f"    {m.kind} to MessageInfo({m.kind}, \"{m.name}\", {m.lane}, {'true' if m.mutating else 'false'}, "
          f"{m.direction}, Desc.D_{m.name}),")
    w(")\n")
    for s in model.structs.values():
        w(gen_kotlin_struct(model, s))
    return "\n".join(o).rstrip("\n") + "\n"


def gen_kotlin_struct(model, s):
    o = []
    w = o.append
    b = []
    bw = b.append
    N = s.name
    members = ["_s"] + (["which"] if s.union_fields else [])
    for f in s.fields:
        members += [f.name] + ([f"has{f.pascal}"] if f.is_ptr else []) + ([f"{f.name}Bytes"] if f.kind == "text" else [])
    if len(set(members)) != len(members):
        raise SchemaError(f"{N}: Kotlin member names collide")
    head = f": kind {s.kind}, lane {model.lane_name(s)}{', mutating' if s.mutating else ''}." if s.kind is not None else "."
    w(f"/** {N}{head} */")
    w(f"class {N}(val _s: StructReader) {{")
    bw(f"class {N}Builder(val _s: StructBuilder) {{")
    if s.kind is not None:
        w("    companion object {")
        w(f"        const val KIND: Int = {s.kind}")
        w(f"        fun root(m: Message): {N} = {N}(m.root())")
        w(f"        fun decode(lane: Int, payload: ByteBuffer): {N} = {N}(decodeFrame(KIND, lane, payload).root())")
        w(f"        fun decodePacked(lane: Int, payload: ByteBuffer): {N} = {N}(decodeFramePacked(KIND, lane, payload).root())")
        w("    }\n")
        bw("    companion object {")
        bw(f"        fun initRoot(b: Builder): {N}Builder = {N}Builder(b.root({s.data_words}, {s.pointers}))")
        bw("    }\n")
        bw(f"    fun finish(): ByteBuffer = _s.b.finish({s.kind})\n")
    if s.union_fields:
        w("    object Which {")
        for f in s.union_fields:
            w(f"        const val {upper(f.name)}: Int = {f.disc}")
        w("    }\n")
        w(f"    val which: Int get() = _s.u16({2 * s.disc_offset})")
    for f in s.fields:
        P = f.pascal
        guard = f"which == {f.disc}" if f.disc is not None else None
        setdisc = f"        _s.setU16({2 * s.disc_offset}, {f.disc})\n" if f.disc is not None else ""
        R = f"{N}Builder"
        if not f.is_ptr:
            d = f.default_bits
            bo = f.byte_offset
            if f.kind == "bool":
                t = "Boolean"
                expr = f"_s.bool({f.offset})" + (" != true" if f.default else "")
                setter = f"_s.setBool({f.offset}, {'!v' if f.default else 'v'})"
                dflt = "true" if f.default else "false"
            elif f.kind == "enum":
                t = f.enum_name
                raw = f"_s.u16({bo})" + (f" xor {d}" if d else "")
                setter = f"_s.setU16({bo}, v.raw" + (f" xor {d}" if d else "") + ")"
                if kt_closed(model, t):
                    t += "?"
                    expr = f"{f.enum_name}.of({raw})"
                    dflt = f"{f.enum_name}.of({f.default})"
                else:
                    expr = f"{t}({raw})"
                    dflt = f"{t}({f.default})"
            else:
                t = KT_TYPE[f.kind]
                fn, set_fn, lit = {"uint8": ("u8", "setU8", str), "uint16": ("u16", "setU16", str),
                                   "uint32": ("u32", "setU32", lambda x: f"{x}L"),
                                   "int32": ("i32", "setI32", kt_int), "uint64": ("u64", "setU64", kt_long)}[f.kind]
                dv = f.default
                expr = f"_s.{fn}({bo})" + (f" xor {lit(dv)}" if dv else "")
                setter = f"_s.{set_fn}({bo}, v" + (f" xor {lit(dv)}" if dv else "") + ")"
                dflt = lit(dv)
            if guard:
                expr = f"if ({guard}) {expr} else {dflt}"
            w(f"    val {f.name}: {t} get() = {expr}")
            vt = t.rstrip("?")
            bw(f"    fun set{P}(v: {vt}): {R} {{\n{setdisc}        {setter}\n        return this\n    }}")
            continue
        idx = f.offset
        w(f"    val has{P}: Boolean get() = " + (f"{guard} && " if guard else "") + f"_s.has({idx})")
        g = f"if ({guard}) " if guard else ""
        if f.kind == "text":
            w(f"    val {f.name}: String get() = {g}_s.text({idx})" + (' else ""' if guard else ""))
            w(f"    val {f.name}Bytes: ByteBuffer get() = {g}_s.textBytes({idx})" + (" else EMPTY_BYTES" if guard else ""))
            for vt in ("String", "ByteArray"):
                bw(f"    fun set{P}(v: {vt}): {R} {{\n{setdisc}        _s.setText({idx}, v)\n        return this\n    }}")
        elif f.kind == "data":
            w(f"    val {f.name}: ByteBuffer get() = {g}_s.data({idx})" + (" else EMPTY_BYTES" if guard else ""))
            for vt in ("ByteArray", "ByteBuffer"):
                bw(f"    fun set{P}(v: {vt}): {R} {{\n{setdisc}        _s.setData({idx}, v)\n        return this\n    }}")
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            w(f"    val {f.name}: {S.name} get() = {S.name}({g}_s.struct({idx})" + (" else EMPTY_STRUCT" if guard else "") + ")")
            bw(f"    fun init{P}(): {S.name}Builder {{\n{setdisc}        return {S.name}Builder(_s.initStruct({idx}, {S.data_words}, {S.pointers}))\n    }}")
        else:
            e = f.elem["kind"]
            if e == "struct":
                S = model.structs[f.elem["name"]]
                w(f"    val {f.name}: StructList<{S.name}> get() = StructList(_s.list({idx})) {{ {S.name}(it) }}")
                bw(f"    fun init{P}(n: Int): StructListBuilder<{S.name}Builder> {{\n{setdisc}        return StructListBuilder("
                   f"_s.initStructList({idx}, n, {S.data_words}, {S.pointers})) {{ {S.name}Builder(it) }}\n    }}")
            else:
                L = "DataList" if e == "data" else "TextList"
                w(f"    val {f.name}: {L} get() = {L}(_s.list({idx}))")
                bw(f"    fun init{P}(n: Int): ListBuilder {{\n{setdisc}        return _s.initPtrList({idx}, n)\n    }}")
    w("}\n")
    bw("}\n")
    return "\n".join(o + b)


KT_TEST_RT = r'''
fun hex(s: String): ByteArray = ByteArray(s.length / 2) { s.substring(2 * it, 2 * it + 2).toInt(16).toByte() }
fun toHex(b: ByteBuffer): String { val sb = StringBuilder(); for (i in b.position() until b.limit()) sb.append(String.format("%02x", b.get(i).toInt() and 0xFF)); return sb.toString() }
fun toHex(b: ByteArray): String = toHex(ByteBuffer.wrap(b))
fun js(s: String): String {
    val sb = StringBuilder("\"")
    for (ch in s) {
        when {
            ch == '"' -> sb.append("\\\"")
            ch == '\\' -> sb.append("\\\\")
            ch == '\n' -> sb.append("\\n")
            ch == '\r' -> sb.append("\\r")
            ch == '\t' -> sb.append("\\t")
            ch == '\b' -> sb.append("\\b")
            ch == '\u000c' -> sb.append("\\f")
            ch.code < 0x20 -> sb.append(String.format("\\u%04x", ch.code))
            else -> sb.append(ch)
        }
    }
    return sb.append('"').toString()
}
class Vec(val name: String, val kind: Int, val build: (Builder) -> Unit, val json: String)
fun statusOf(e: Throwable): String = if (e is ProtoException) Status.name(e.status) else throw e
'''
KT_TEST_MAIN = r'''
fun selfTest(): Int {
    var checks = 0
    var failures = 0
    fun check(ok: Boolean, msg: String) { checks++; if (!ok) { failures++; System.err.println("FAIL " + msg) } }
    for (v in VECTORS) {
        val info = MESSAGES[v.kind]!!
        val b = Builder(); v.build(b); val msg = b.finish(v.kind)
        val got = dumpKind(v.kind, decodeFrame(v.kind, info.lane, msg))
        check(got == v.json, "${v.name}: dump\n got  $got\n want ${v.json}")
        val fixed = Builder(ByteArray(1 shl 17)); v.build(fixed)
        check(toHex(fixed.finish(v.kind)) == toHex(msg), "${v.name}: fixed")
        var small = "OK"
        try { val sb = Builder(ByteArray(64)); v.build(sb); sb.finish(v.kind) } catch (e: Exception) { small = statusOf(e) }
        check(if (msg.remaining() <= 64) small == "OK" else small == "ERR_BUFFER", "${v.name}: small $small")
        val packed = pack(msg)
        check(toHex(unpack(ByteBuffer.wrap(packed))) == toHex(msg), "${v.name}: unpack")
        check(dumpKind(v.kind, decodeFramePacked(v.kind, info.lane, ByteBuffer.wrap(packed))) == v.json, "${v.name}: packed decode")
        var cut = 0
        while (cut < msg.remaining()) {
            var rejected = false
            try { decodeFrame(v.kind, info.lane, ByteBuffer.wrap(hex(toHex(msg)), 0, cut)) } catch (e: Exception) { rejected = statusOf(e) != "OK" }
            check(rejected, "${v.name}: truncated at $cut")
            cut += 1 + (cut shr 2)
        }
        var lane = "OK"
        try { decodeFrame(v.kind, (info.lane + 1) and 3, msg) } catch (e: Exception) { lane = statusOf(e) }
        check(lane == "ERR_LANE", "${v.name}: lane")
    }
    println("Kotlin borg_proto: $checks checks, $failures failures")
    return if (failures != 0) 1 else 0
}

fun main(args: Array<String>) {
    when (args.getOrNull(0)) {
        "encode" -> for (v in VECTORS) {
            val b = Builder(); v.build(b); val msg = b.finish(v.kind)
            println("${v.name} ${v.kind} ${toHex(msg)} ${toHex(pack(msg))}")
        }
        "decode" -> {
            val sb = StringBuilder()
            for (line in System.`in`.bufferedReader().readLines()) {
                if (line.isBlank()) continue
                val p = line.trim().split(Regex("\\s+"))
                try {
                    val k = p[0].toInt()
                    val bytes = ByteBuffer.wrap(hex(p.getOrElse(3) { "" }))
                    val m = if (p[2] == "1") decodeFramePacked(k, p[1].toInt(), bytes) else decodeFrame(k, p[1].toInt(), bytes)
                    sb.append("OK ").append(dumpKind(k, m)).append('\n')
                } catch (e: Exception) { sb.append(statusOf(e)).append('\n') }
            }
            print(sb)
        }
        else -> System.exit(selfTest())
    }
}
'''

def kt_str(s):
    out = []
    for ch in s:
        c = ord(ch)
        if ch in '"\\$':
            out.append("\\" + ch)
        elif ch == "\n":
            out.append("\\n")
        elif 0x20 <= c < 0x7F:
            out.append(ch)
        elif c > 0xFFFF:
            c -= 0x10000
            out.append("\\u%04x\\u%04x" % (0xD800 + (c >> 10), 0xDC00 + (c & 0x3FF)))
        else:
            out.append("\\u%04x" % c)
    return '"' + "".join(out) + '"'

def kt_lit(model, f, v):
    if f.kind == "bool": return "true" if v else "false"
    if f.kind == "uint32": return f"{v}L"
    if f.kind == "int32": return kt_int(v)
    if f.kind == "uint64": return kt_long(v)
    if f.kind == "enum":
        return f"{f.enum_name}.of({v})!!" if kt_closed(model, f.enum_name) else f"{f.enum_name}({v})"
    return str(v)

def kt_emit_build(model, st, var, val, w, ind, names):
    by = {f.name: f for f in st.fields}
    for name, v in val.items():
        f = by[name]; P = f.pascal
        if not f.is_ptr: w(f"{ind}{var}.set{P}({kt_lit(model, f, v)})")
        elif f.kind == "text": w(f"{ind}{var}.set{P}({kt_str(v)})")
        elif f.kind == "data": w(f'{ind}{var}.set{P}(hex("{v.hex()}"))')
        elif f.kind == "struct":
            c = names("s"); w(f"{ind}run {{"); w(f"{ind}    val {c} = {var}.init{P}()")
            kt_emit_build(model, model.structs[f.struct_name], c, v, w, ind + "    ", names); w(f"{ind}}}")
        else:
            e = f.elem["kind"]; lv = names("l")
            w(f"{ind}run {{"); w(f"{ind}    val {lv} = {var}.init{P}({len(v)})")
            for i, x in enumerate(v):
                if e == "struct":
                    c = names("e"); w(f"{ind}    run {{"); w(f"{ind}        val {c} = {lv}[{i}]")
                    kt_emit_build(model, model.structs[f.elem["name"]], c, x, w, ind + "        ", names); w(f"{ind}    }}")
                elif e == "data": w(f'{ind}    {lv}.setData({i}, hex("{x.hex()}"))')
                else: w(f"{ind}    {lv}.setText({i}, {kt_str(x)})")
            w(f"{ind}}}")

def kt_dump_value(model, f, expr, has):
    if not f.is_ptr:
        if f.kind == "uint64": return f"java.lang.Long.toUnsignedString({expr})"
        if f.kind == "enum": return f"({expr}?.raw).toString()" if kt_closed(model, f.enum_name) else f"{expr}.raw.toString()"
        return f"{expr}.toString()"
    if f.kind == "text": return f'(if ({has}) js({expr}) else "null")'
    if f.kind == "data": return f'(if ({has}) "\\"" + toHex({expr}) + "\\"" else "null")'
    if f.kind == "struct": return f'(if ({has}) dump{f.struct_name}({expr}) else "null")'
    e = f.elem["kind"]
    if e == "struct": item = f'{expr}.joinToString(",") {{ dump{f.elem["name"]}(it) }}'
    elif e == "data": item = f'{expr}.joinToString(",") {{ "\\"" + toHex(it) + "\\"" }}'
    else: item = f'{expr}.joinToString(",") {{ js(it) }}'
    return f'(if ({has}) "[" + {item} + "]" else "null")'

def kt_dump(model, s):
    o = [f"fun dump{s.name}(r: {s.name}): String {{", "    val out = ArrayList<String>()"]; w = o.append
    if s.union_fields:
        w('    out.add("\\"which\\":" + r.which)'); w("    when (r.which) {")
        for f in s.union_fields:
            w(f'        {f.disc} -> out.add("\\"{f.name}\\":" + {kt_dump_value(model, f, "r." + f.name, "r.has" + f.pascal)})')
        w("    }")
    for f in s.fields:
        if f.disc is None:
            w(f'    out.add("\\"{f.name}\\":" + {kt_dump_value(model, f, "r." + f.name, "r.has" + f.pascal)})')
    w('    return "{" + out.joinToString(",") + "}"'); w("}")
    return "\n".join(o)

def gen_kt_test(model, vecs):
    o = ["// Borg Protocol v2 Kotlin codec tests and interop harness. GENERATED by tools/gen_capnp.py.",
         "// Modes like test_borg_proto.ts: (none) self-test, encode, decode.",
         "package borg.proto", "", "import java.nio.ByteBuffer", KT_TEST_RT]; w = o.append
    for s in model.structs.values(): w(kt_dump(model, s))
    w("fun dumpKind(kind: Int, m: Message): String = when (kind) {")
    for m in model.messages: w(f"    {m.kind} -> dump{m.name}({m.name}.root(m))")
    w('    else -> "null"\n}\n')
    for i, v in enumerate(vecs):
        st = model.structs[v["struct"]]
        w(f"fun build{i}(b: Builder) {{"); w(f"    val r = {st.name}Builder.initRoot(b)")
        n = _Names(); lines = []
        kt_emit_build(model, st, "r", v["value"], lines.append, "    ", n)
        o.extend(lines); w("}")
    w("val VECTORS: List<Vec> = listOf(")
    for i, v in enumerate(vecs):
        st = model.structs[v["struct"]]
        w(f'    Vec("{v["name"]}", {v["kind"]}, ::build{i}, {kt_str(canonical(expected_json(model, st, v["value"])))}),')
    w(")")
    w(KT_TEST_MAIN)
    return "\n".join(o) + "\n"


# ---------------------------------------------------------------------------------------------
# Swift

SW_RT = r'''
public struct ProtoError: Error, Sendable, CustomStringConvertible {
    public let status: Int32
    public init(_ status: Int32) { self.status = status }
    public var description: String { statusName(status) }
}

private let maxSegments = 64
private let elemBits = [0, 1, 8, 16, 32, 64]

@inline(__always) private func le(_ p: UnsafeRawBufferPointer, _ o: Int, _ n: Int) -> UInt64 {
    var v: UInt64 = 0
    for k in 0..<n { v |= UInt64(p[o + k]) << (8 * k) }
    return v
}

struct Resolved {
    let seg: Int
    let lo: UInt32
    let hi: UInt32
    let at: Int
}

struct ListInfo {
    let seg: Int
    let at: Int
    let count: Int
    let words: Int
    let es: Int
    let dw: Int
    let pc: Int
}

/// A received message. Borrows the caller's bytes (`Data` is copy-on-write; segments are never copied).
public struct ProtoMessage: Sendable {
    public let bytes: Data
    let segOff: [Int]
    let segWords: [Int]
    public var traversalLimitWords = ProtoConstants.traversalLimitWords
    public var nestingLimit = ProtoConstants.nestingLimit

    init(bytes: Data, segOff: [Int], segWords: [Int]) {
        self.bytes = bytes
        self.segOff = segOff
        self.segWords = segWords
    }

    /// Parses the standard segment table (no copy).
    public static func parse(_ buf: Data) throws -> ProtoMessage {
        if buf.count < 8 { throw ProtoError(Status.errTruncated) }
        let count = buf.withUnsafeBytes { Int(le($0, 0, 4)) } + 1
        if count > maxSegments { throw ProtoError(Status.errLimit) }
        let header = (4 * (count + 1) + 7) & ~7
        if buf.count < header { throw ProtoError(Status.errTruncated) }
        var total = header
        var offs: [Int] = []
        var words: [Int] = []
        for i in 0..<count {
            let w = buf.withUnsafeBytes { Int(le($0, 4 + 4 * i, 4)) }
            if total + w * 8 > buf.count { throw ProtoError(Status.errTruncated) }
            offs.append(total)
            words.append(w)
            total += w * 8
        }
        if total != buf.count { throw ProtoError(Status.errFormat) }
        if words[0] == 0 { throw ProtoError(Status.errBounds) }
        return ProtoMessage(bytes: buf, segOff: offs, segWords: words)
    }

    public var segmentCount: Int { segWords.count }

    /// Little-endian load of n bytes at byte offset `byte` of segment `seg`; 0 when out of range.
    func ld(_ seg: Int, _ byte: Int, _ n: Int) -> UInt64 {
        guard seg >= 0, seg < segWords.count, byte >= 0, byte + n <= segWords[seg] * 8 else { return 0 }
        let o = segOff[seg] + byte
        return bytes.withUnsafeBytes { le($0, o, n) }
    }

    func lo32(_ seg: Int, _ idx: Int) -> UInt32 { UInt32(truncatingIfNeeded: ld(seg, idx * 8, 4)) }
    func hi32(_ seg: Int, _ idx: Int) -> UInt32 { UInt32(truncatingIfNeeded: ld(seg, idx * 8 + 4, 4)) }
    func isNull(_ seg: Int, _ idx: Int) -> Bool { ld(seg, idx * 8, 8) == 0 }

    public func root() -> StructReader {
        StructReader(m: self, seg: 0, dataOff: 0, ptrOff: 0, dataWords: 0, ptrCount: 1).child(0)
    }

    /// Validates the whole reachable message against desc (bounds, limits, schema constraints).
    public func validate(_ desc: StructDesc) throws {
        var w = Walk(m: self, left: traversalLimitWords)
        try w.structPtr(0, 0, desc, 0)
    }

    /// Resolves the pointer at (seg, idx), following far pointers.
    func resolve(_ seg: Int, _ idx: Int) throws -> Resolved {
        let lo = lo32(seg, idx)
        let hi = hi32(seg, idx)
        if (lo & 3) != 2 { return Resolved(seg: seg, lo: lo, hi: hi, at: idx + 1 + Int(Int32(bitPattern: lo) >> 2)) }
        let sid = Int(hi)
        let pad = Int(lo >> 3)
        if sid >= segWords.count { throw ProtoError(Status.errBounds) }
        if (lo & 4) == 0 {
            if pad + 1 > segWords[sid] { throw ProtoError(Status.errBounds) }
            let qlo = lo32(sid, pad)
            if (qlo & 3) == 2 { throw ProtoError(Status.errFormat) }
            return Resolved(seg: sid, lo: qlo, hi: hi32(sid, pad), at: pad + 1 + Int(Int32(bitPattern: qlo) >> 2))
        }
        if pad + 2 > segWords[sid] { throw ProtoError(Status.errBounds) }
        let llo = lo32(sid, pad)
        let tlo = lo32(sid, pad + 1)
        if (llo & 7) != 2 || (tlo & 3) == 2 { throw ProtoError(Status.errFormat) }
        let sid2 = Int(hi32(sid, pad))
        if sid2 >= segWords.count { throw ProtoError(Status.errBounds) }
        return Resolved(seg: sid2, lo: tlo, hi: hi32(sid, pad + 1), at: Int(llo >> 3))
    }

    func inBounds(_ seg: Int, _ at: Int, _ words: Int) -> Bool {
        at >= 0 && at <= segWords[seg] && words <= segWords[seg] - at
    }

    func listInfo(_ r: Resolved) throws -> ListInfo {
        let es = Int(r.hi & 7)
        let count = Int(r.hi >> 3)
        if es == 7 {
            if !inBounds(r.seg, r.at, count + 1) { throw ProtoError(Status.errBounds) }
            let tlo = lo32(r.seg, r.at)
            let thi = hi32(r.seg, r.at)
            if (tlo & 3) != 0 { throw ProtoError(Status.errFormat) }
            let n = Int(tlo >> 2)
            let dw = Int(thi & 0xFFFF)
            let pc = Int(thi >> 16)
            if n * (dw + pc) > count { throw ProtoError(Status.errBounds) }
            return ListInfo(seg: r.seg, at: r.at + 1, count: n, words: count, es: es, dw: dw, pc: pc)
        }
        let words = es == 6 ? count : (count * elemBits[es] + 63) / 64
        if !inBounds(r.seg, r.at, words) { throw ProtoError(Status.errBounds) }
        return ListInfo(seg: r.seg, at: r.at, count: count, words: words, es: es, dw: 0, pc: es == 6 ? 1 : 0)
    }
}

/// Validator descriptor tables (generated).
public struct FieldDesc: Sendable {
    public let kind: Int
    public let flags: Int
    public let disc: Int
    public let slot: Int
    public let minLen: Int
    public let maxLen: Int
    public let fixedLen: Int
    public let maxCount: Int
    public let enumCount: Int
    public let sub: StructDesc?
}

public final class StructDesc: Sendable {
    public let name: String
    public let dataWords: Int
    public let ptrCount: Int
    public let hasUnion: Bool
    public let discOffset: Int
    public let fields: [FieldDesc]
    init(name: String, dataWords: Int, ptrCount: Int, hasUnion: Bool, discOffset: Int, fields: [FieldDesc]) {
        self.name = name
        self.dataWords = dataWords
        self.ptrCount = ptrCount
        self.hasUnion = hasUnion
        self.discOffset = discOffset
        self.fields = fields
    }
}

private let kText = 1, kData = 2, kStruct = 3, kListStruct = 4, kListText = 6, kEnum = 7
private let fOptional = 1, fUuidV7 = 2

/// Strict UTF-8 check (rejects overlongs, surrogates and code points above U+10FFFF).
private func utf8Valid(_ p: UnsafeRawBufferPointer) -> Bool {
    var i = 0
    let n = p.count
    while i < n {
        let c = p[i]
        if c < 0x80 {
            i += 1
            continue
        }
        var need = 0
        var lo: UInt8 = 0x80
        var hi: UInt8 = 0xBF
        switch c {
        case 0xC2...0xDF: need = 1
        case 0xE0: need = 2; lo = 0xA0
        case 0xE1...0xEC, 0xEE...0xEF: need = 2
        case 0xED: need = 2; hi = 0x9F
        case 0xF0: need = 3; lo = 0x90
        case 0xF1...0xF3: need = 3
        case 0xF4: need = 3; hi = 0x8F
        default: return false
        }
        if n - i <= need { return false }
        let b1 = p[i + 1]
        if b1 < lo || b1 > hi { return false }
        var k = 2
        while k <= need {
            let b = p[i + k]
            if b < 0x80 || b > 0xBF { return false }
            k += 1
        }
        i += need + 1
    }
    return true
}

private func checkBlob(_ f: FieldDesc, _ p: UnsafeRawBufferPointer, _ text: Bool) -> Int32 {
    let n = p.count
    if f.maxLen != 0 && n > f.maxLen { return Status.errLimit }
    if n < f.minLen || (f.fixedLen != 0 && n != f.fixedLen) { return Status.errValue }
    if (f.flags & fUuidV7) != 0 && (n != 16 || (p[6] >> 4) != 7 || (p[8] & 0xC0) != 0x80) { return Status.errValue }
    if text && !utf8Valid(p) { return Status.errUtf8 }
    return Status.ok
}

struct Walk {
    let m: ProtoMessage
    var left: Int

    mutating func spend(_ words: Int) throws {
        if words > left { throw ProtoError(Status.errTraversal) }
        left -= words
    }

    mutating func anyPtr(_ seg: Int, _ idx: Int, _ depth: Int) throws {
        if m.isNull(seg, idx) { return }
        if depth >= m.nestingLimit { throw ProtoError(Status.errNesting) }
        let r = try m.resolve(seg, idx)
        let type = r.lo & 3
        if type == 0 {
            let dw = Int(r.hi & 0xFFFF)
            let pc = Int(r.hi >> 16)
            if !m.inBounds(r.seg, r.at, dw + pc) { throw ProtoError(Status.errBounds) }
            try spend(dw + pc)
            for i in 0..<pc { try anyPtr(r.seg, r.at + dw + i, depth + 1) }
            return
        }
        if type != 1 { throw ProtoError(Status.errFormat) }
        let li = try m.listInfo(r)
        let per = li.dw + li.pc
        try spend(li.es == 7 ? li.words + 1 + (per != 0 ? 0 : li.count) : li.es == 0 ? li.count : li.words)
        if li.es < 6 { return }
        for i in 0..<li.count {
            for p in 0..<li.pc { try anyPtr(li.seg, li.at + i * per + li.dw + p, depth + 1) }
        }
    }

    mutating func blob(_ seg: Int, _ idx: Int, _ f: FieldDesc, _ text: Bool, _ depth: Int) throws {
        if m.isNull(seg, idx) {
            if (f.flags & fOptional) != 0 { return }
            if f.minLen != 0 || f.fixedLen != 0 || (f.flags & fUuidV7) != 0 { throw ProtoError(Status.errValue) }
            return
        }
        if depth >= m.nestingLimit { throw ProtoError(Status.errNesting) }
        let r = try m.resolve(seg, idx)
        if (r.lo & 3) != 1 || (r.hi & 7) != 2 { throw ProtoError(Status.errFormat) }
        let li = try m.listInfo(r)
        try spend(li.words)
        let start = m.segOff[li.seg] + li.at * 8
        let st: Int32 = m.bytes.withUnsafeBytes { all in
            var p = UnsafeRawBufferPointer(rebasing: all[start..<(start + li.count)])
            if text {
                if p.count == 0 || p[p.count - 1] != 0 { return Status.errFormat }
                p = UnsafeRawBufferPointer(rebasing: p[0..<(p.count - 1)])
            }
            return checkBlob(f, p, text)
        }
        if st != Status.ok { throw ProtoError(st) }
    }

    mutating func structPtr(_ seg: Int, _ idx: Int, _ d: StructDesc, _ depth: Int) throws {
        if m.isNull(seg, idx) { return try body(0, 0, 0, 0, d, depth) }
        if depth >= m.nestingLimit { throw ProtoError(Status.errNesting) }
        let r = try m.resolve(seg, idx)
        if (r.lo & 3) != 0 { throw ProtoError(Status.errFormat) }
        let dw = Int(r.hi & 0xFFFF)
        let pc = Int(r.hi >> 16)
        if !m.inBounds(r.seg, r.at, dw + pc) { throw ProtoError(Status.errBounds) }
        try spend(dw + pc)
        try body(r.seg, r.at, dw, pc, d, depth + 1)
    }

    mutating func list(_ seg: Int, _ idx: Int, _ f: FieldDesc, _ depth: Int) throws {
        if m.isNull(seg, idx) { return }
        if depth >= m.nestingLimit { throw ProtoError(Status.errNesting) }
        let r = try m.resolve(seg, idx)
        if (r.lo & 3) != 1 { throw ProtoError(Status.errFormat) }
        let es = Int(r.hi & 7)
        if es != (f.kind == kListStruct ? 7 : 6) { throw ProtoError(Status.errFormat) }
        let li = try m.listInfo(r)
        if li.count > f.maxCount { throw ProtoError(Status.errLimit) }
        let per = li.dw + li.pc
        try spend(es == 7 ? li.words + 1 + (per != 0 ? 0 : li.count) : li.words)
        for i in 0..<li.count {
            let at = li.at + i * per
            if f.kind == kListStruct {
                try body(li.seg, at, li.dw, li.pc, f.sub!, depth + 1)
            } else {
                try blob(li.seg, at, f, f.kind == kListText, depth + 1)
            }
        }
    }

    mutating func body(_ seg: Int, _ data: Int, _ dw: Int, _ pc: Int, _ d: StructDesc, _ depth: Int) throws {
        let s = StructReader(m: m, seg: seg, dataOff: data, ptrOff: data + dw, dataWords: dw, ptrCount: pc)
        let which = d.hasUnion ? Int(s.u16(2 * d.discOffset)) : 0xFFFF
        var claimed = [Bool](repeating: false, count: pc)
        for f in d.fields {
            if f.disc != 0xFFFF && f.disc != which { continue }
            if f.kind == kEnum {
                if Int(s.u16(2 * f.slot)) >= f.enumCount { throw ProtoError(Status.errValue) }
                continue
            }
            if f.slot >= pc {
                if f.kind == kText || f.kind == kData {
                    if (f.flags & fOptional) == 0 && (f.minLen != 0 || f.fixedLen != 0 || (f.flags & fUuidV7) != 0) {
                        throw ProtoError(Status.errValue)
                    }
                } else if f.kind == kStruct {
                    try body(0, 0, 0, 0, f.sub!, depth)
                }
                continue
            }
            claimed[f.slot] = true
            let at = data + dw + f.slot
            if f.kind == kText {
                try blob(seg, at, f, true, depth)
            } else if f.kind == kData {
                try blob(seg, at, f, false, depth)
            } else if f.kind == kStruct {
                try structPtr(seg, at, f.sub!, depth)
            } else {
                try list(seg, at, f, depth)
            }
        }
        for i in 0..<pc where !claimed[i] { try anyPtr(seg, data + dw + i, depth) }
    }
}

/// Zero-copy struct view. Accessors are bounds-checked and return defaults on malformed input.
public struct StructReader: Sendable {
    let m: ProtoMessage?
    let seg: Int
    let dataOff: Int
    let ptrOff: Int
    public let dataWords: Int
    public let ptrCount: Int

    public static let empty = StructReader(m: nil, seg: 0, dataOff: 0, ptrOff: 0, dataWords: 0, ptrCount: 0)

    private func ld(_ off: Int, _ n: Int) -> UInt64 {
        guard let m, off + n <= dataWords * 8 else { return 0 }
        return m.ld(seg, dataOff * 8 + off, n)
    }
    public func u8(_ off: Int) -> UInt8 { UInt8(truncatingIfNeeded: ld(off, 1)) }
    public func u16(_ off: Int) -> UInt16 { UInt16(truncatingIfNeeded: ld(off, 2)) }
    public func u32(_ off: Int) -> UInt32 { UInt32(truncatingIfNeeded: ld(off, 4)) }
    public func i32(_ off: Int) -> Int32 { Int32(truncatingIfNeeded: ld(off, 4)) }
    public func u64(_ off: Int) -> UInt64 { ld(off, 8) }
    public func bool(_ bit: Int) -> Bool { ((u8(bit >> 3) >> UInt8(bit & 7)) & 1) == 1 }

    public func has(_ idx: Int) -> Bool {
        guard let m else { return false }
        return idx < ptrCount && !m.isNull(seg, ptrOff + idx)
    }

    private func listPtr(_ idx: Int) -> ListInfo? {
        guard has(idx), let m, let r = try? m.resolve(seg, ptrOff + idx), (r.lo & 3) == 1 else { return nil }
        return try? m.listInfo(r)
    }

    /// Zero-copy view of a Data (or Text, including its NUL) field. The slice keeps the message's indices.
    public func blob(_ idx: Int) -> Data {
        guard let li = listPtr(idx), li.es == 2, let m else { return Data() }
        let s = m.bytes.startIndex + m.segOff[li.seg] + li.at * 8
        return m.bytes[s..<(s + li.count)]
    }

    /// Zero-copy UTF-8 bytes of a Text field (without the NUL).
    public func textBytes(_ idx: Int) -> Data {
        let b = blob(idx)
        if let last = b.last, last == 0 { return b.dropLast() }
        return Data()
    }

    public func text(_ idx: Int) -> String {
        String(decoding: textBytes(idx), as: UTF8.self)
    }

    public func child(_ idx: Int) -> StructReader {
        guard has(idx), let m, let r = try? m.resolve(seg, ptrOff + idx), (r.lo & 3) == 0 else { return .empty }
        let dw = Int(r.hi & 0xFFFF)
        let pc = Int(r.hi >> 16)
        if !m.inBounds(r.seg, r.at, dw + pc) { return .empty }
        return StructReader(m: m, seg: r.seg, dataOff: r.at, ptrOff: r.at + dw, dataWords: dw, ptrCount: pc)
    }

    public func list(_ idx: Int) -> ListReader {
        guard let li = listPtr(idx), li.es == 6 || li.es == 7 else { return .empty }
        return ListReader(m: m, seg: li.seg, start: li.at, count: li.count, step: li.dw + li.pc, dataWords: li.dw, ptrCount: li.pc)
    }
}

/// Zero-copy list view; element i is a struct (a pointer list is viewed as 1-pointer structs).
public struct ListReader: Sendable {
    let m: ProtoMessage?
    let seg: Int
    let start: Int
    public let count: Int
    let step: Int
    let dataWords: Int
    let ptrCount: Int

    public static let empty = ListReader(m: nil, seg: 0, start: 0, count: 0, step: 0, dataWords: 0, ptrCount: 0)

    public func elem(_ i: Int) -> StructReader {
        if i < 0 || i >= count { return .empty }
        let at = start + i * step
        return StructReader(m: m, seg: seg, dataOff: at, ptrOff: at + dataWords, dataWords: dataWords, ptrCount: ptrCount)
    }
    public func data(_ i: Int) -> Data { elem(i).blob(0) }
    public func textBytes(_ i: Int) -> Data { elem(i).textBytes(0) }
    public func text(_ i: Int) -> String { elem(i).text(0) }
}

/// Generated struct readers.
public protocol ProtoStruct: Sendable {
    init(_ s: StructReader)
}

/// Typed zero-copy list of structs.
public struct StructList<T: ProtoStruct>: RandomAccessCollection, Sendable {
    public let list: ListReader
    public init(_ list: ListReader) { self.list = list }
    public var startIndex: Int { 0 }
    public var endIndex: Int { list.count }
    public subscript(position: Int) -> T { T(list.elem(position)) }
}

// ---- Frames -------------------------------------------------------------------------------

public func frameCheck(kind: Int, lane: Int, payloadLen: Int) throws {
    guard let info = messageInfo(kind) else { throw ProtoError(Status.errKind) }
    if lane != Int(info.lane.rawValue) { throw ProtoError(Status.errLane) }
    if payloadLen > ProtoConstants.maxFramePayload { throw ProtoError(Status.errLimit) }
    if lane == Int(Lane.l3Bulk.rawValue) && payloadLen > ProtoConstants.bulkMaxPayload { throw ProtoError(Status.errLimit) }
}

/// Checks kind/lane/size, parses and validates a frame payload; returns the zero-copy message.
public func decodeFrame(kind: Int, lane: Int, _ payload: Data) throws -> ProtoMessage {
    try frameCheck(kind: kind, lane: lane, payloadLen: payload.count)
    let m = try ProtoMessage.parse(payload)
    try m.validate(messageInfo(kind)!.desc)
    return m
}

/// Same for a standard packed payload, unpacked into at most maxUnpacked bytes.
public func decodeFramePacked(kind: Int, lane: Int, _ payload: Data, maxUnpacked: Int = 1 << 18) throws -> ProtoMessage {
    try frameCheck(kind: kind, lane: lane, payloadLen: payload.count)
    let m = try ProtoMessage.parse(try unpack(payload, maxLen: maxUnpacked))
    try m.validate(messageInfo(kind)!.desc)
    return m
}

// ---- Packing ------------------------------------------------------------------------------

public func pack(_ input: Data) throws -> Data {
    if input.count % 8 != 0 { throw ProtoError(Status.errArg) }
    let src = [UInt8](input)
    var out: [UInt8] = []
    out.reserveCapacity(src.count + src.count / 8 * 2 + 16)
    var i = 0
    while i < src.count {
        let tagAt = out.count
        out.append(0)
        var tag: UInt8 = 0
        for k in 0..<8 {
            let b = src[i + k]
            if b != 0 {
                tag |= UInt8(1) << UInt8(k)
                out.append(b)
            }
        }
        out[tagAt] = tag
        i += 8
        if tag == 0 {
            var n = 0
            while n < 255 && i < src.count && isZeroWord(src, i) {
                n += 1
                i += 8
            }
            out.append(UInt8(n))
        } else if tag == 0xFF {
            let start = i
            var n = 0
            while n < 255 && i < src.count {
                var zeros = 0
                for k in 0..<8 where src[i + k] == 0 { zeros += 1 }
                if zeros >= 2 { break }
                n += 1
                i += 8
            }
            out.append(UInt8(n))
            out.append(contentsOf: src[start..<i])
        }
    }
    return Data(out)
}

private func isZeroWord(_ b: [UInt8], _ i: Int) -> Bool {
    for k in 0..<8 where b[i + k] != 0 { return false }
    return true
}

public func unpack(_ input: Data, maxLen: Int = 1 << 18) throws -> Data {
    let src = [UInt8](input)
    var out: [UInt8] = []
    out.reserveCapacity(min(maxLen, max(64, src.count * 2)))
    var i = 0
    while i < src.count {
        let tag = src[i]
        i += 1
        if out.count + 8 > maxLen { throw ProtoError(Status.errLimit) }
        for k in 0..<8 {
            if ((tag >> UInt8(k)) & 1) != 0 {
                if i >= src.count { throw ProtoError(Status.errPacked) }
                out.append(src[i])
                i += 1
            } else {
                out.append(0)
            }
        }
        if tag == 0 || tag == 0xFF {
            if i >= src.count { throw ProtoError(Status.errPacked) }
            let n = Int(src[i]) * 8
            i += 1
            if out.count + n > maxLen { throw ProtoError(Status.errLimit) }
            if tag == 0 {
                out.append(contentsOf: repeatElement(UInt8(0), count: n))
            } else {
                if src.count - i < n { throw ProtoError(Status.errPacked) }
                out.append(contentsOf: src[i..<(i + n)])
                i += n
            }
        }
    }
    return Data(out)
}

// ---- Building -----------------------------------------------------------------------------

/// Single-segment builder over a growable arena (or a fixed-capacity one). A reference type with
/// mutable state: not Sendable; build on one task, then send the finished `Data`.
public final class MessageBuilder {
    var buf: [UInt8]
    private let fixed: Bool
    public private(set) var used = 8

    public init() {
        buf = [UInt8](repeating: 0, count: 256)
        fixed = false
    }

    /// Arena of exactly `fixedCapacity` bytes (segment table included); overflow throws ERR_BUFFER.
    public init(fixedCapacity: Int) {
        buf = [UInt8](repeating: 0, count: max(fixedCapacity, 0))
        fixed = true
    }

    /// Allocates zeroed words; returns their segment word index.
    public func alloc(_ words: Int) throws -> Int {
        if words < 0 || words > 0x1FFF_FFFF { throw ProtoError(Status.errBuffer) }
        let need = used + words * 8
        if need > buf.count {
            if fixed { throw ProtoError(Status.errBuffer) }
            var cap = buf.count * 2
            while cap < need { cap *= 2 }
            buf.append(contentsOf: repeatElement(UInt8(0), count: cap - buf.count))
        }
        let at = (used - 8) / 8
        for k in used..<need { buf[k] = 0 }
        used = need
        return at
    }

    func put(_ o: Int, _ v: UInt64, _ n: Int) {
        for k in 0..<n { buf[o + k] = UInt8(truncatingIfNeeded: v >> (8 * k)) }
    }

    func setPtr(_ at: Int, _ target: Int, _ hi: Int, _ type: Int) {
        let off = target - at - 1
        put(8 + at * 8, UInt64(UInt32(truncatingIfNeeded: (off << 2) | type)), 4)
        put(12 + at * 8, UInt64(UInt32(truncatingIfNeeded: hi)), 4)
    }

    public func root(dataWords: Int, ptrCount: Int) throws -> StructBuilder {
        if used != 8 { throw ProtoError(Status.errArg) }
        _ = try alloc(1)
        return try StructBuilder(b: self, dataOff: 0, ptrOff: 0, dataWords: 0, ptrCount: 1).initStruct(0, dataWords, ptrCount)
    }

    /// Writes the segment table and validates the message as `kind`. Returns a copy of the arena.
    public func finish(kind: Int) throws -> Data {
        guard let info = messageInfo(kind) else { throw ProtoError(Status.errKind) }
        if used <= 8 { throw ProtoError(Status.errArg) }
        put(0, 0, 4)
        put(4, UInt64((used - 8) / 8), 4)
        let out = Data(buf[0..<used])
        try ProtoMessage.parse(out).validate(info.desc)
        if out.count > ProtoConstants.maxFramePayload { throw ProtoError(Status.errLimit) }
        if info.lane == .l3Bulk && out.count > ProtoConstants.bulkMaxPayload { throw ProtoError(Status.errLimit) }
        return out
    }
}

public struct StructBuilder {
    public let b: MessageBuilder
    let dataOff: Int
    let ptrOff: Int
    public let dataWords: Int
    public let ptrCount: Int

    private func at(_ off: Int, _ n: Int) throws -> Int {
        if off < 0 || off + n > dataWords * 8 { throw ProtoError(Status.errArg) }
        return 8 + dataOff * 8 + off
    }
    public func setU8(_ off: Int, _ v: UInt8) throws { b.put(try at(off, 1), UInt64(v), 1) }
    public func setU16(_ off: Int, _ v: UInt16) throws { b.put(try at(off, 2), UInt64(v), 2) }
    public func setU32(_ off: Int, _ v: UInt32) throws { b.put(try at(off, 4), UInt64(v), 4) }
    public func setI32(_ off: Int, _ v: Int32) throws { b.put(try at(off, 4), UInt64(UInt32(bitPattern: v)), 4) }
    public func setU64(_ off: Int, _ v: UInt64) throws { b.put(try at(off, 8), v, 8) }
    public func setBool(_ bit: Int, _ v: Bool) throws {
        let o = try at(bit >> 3, 1)
        let mask = UInt8(1) << UInt8(bit & 7)
        b.buf[o] = v ? b.buf[o] | mask : b.buf[o] & ~mask
    }
    private func checkPtr(_ idx: Int) throws {
        if idx < 0 || idx >= ptrCount { throw ProtoError(Status.errArg) }
    }
    public func setBlob(_ idx: Int, _ v: Data) throws { try blob(idx, [UInt8](v), false) }
    public func setText(_ idx: Int, _ v: String) throws { try blob(idx, Array(v.utf8), true) }
    /// Sets a Text field from raw UTF-8 bytes (without the NUL).
    public func setText(_ idx: Int, bytes v: Data) throws { try blob(idx, [UInt8](v), true) }
    private func blob(_ idx: Int, _ v: [UInt8], _ text: Bool) throws {
        try checkPtr(idx)
        let n = v.count + (text ? 1 : 0)
        let at = try b.alloc((n + 7) / 8)
        let o = 8 + at * 8
        b.buf.replaceSubrange(o..<(o + v.count), with: v)
        b.setPtr(ptrOff + idx, at, n * 8 + 2, 1)
    }
    public func initStruct(_ idx: Int, _ dataWords: Int, _ ptrCount: Int) throws -> StructBuilder {
        try checkPtr(idx)
        let at = try b.alloc(dataWords + ptrCount)
        b.setPtr(ptrOff + idx, dataWords + ptrCount != 0 ? at : ptrOff + idx, dataWords | (ptrCount << 16), 0)
        return StructBuilder(b: b, dataOff: at, ptrOff: at + dataWords, dataWords: dataWords, ptrCount: ptrCount)
    }
    public func initStructList(_ idx: Int, _ n: Int, _ dataWords: Int, _ ptrCount: Int) throws -> ListBuilder {
        try checkPtr(idx)
        let words = n * (dataWords + ptrCount)
        if n < 0 || n > 0x1FFF_FFFF || words > 0x1FFF_FFFF { throw ProtoError(Status.errArg) }
        let at = try b.alloc(words + 1)
        b.put(8 + at * 8, UInt64(UInt32(truncatingIfNeeded: n << 2)), 4)
        b.put(12 + at * 8, UInt64(UInt32(truncatingIfNeeded: dataWords | (ptrCount << 16))), 4)
        b.setPtr(ptrOff + idx, at, words * 8 + 7, 1)
        return ListBuilder(b: b, start: at + 1, count: n, step: dataWords + ptrCount, dataWords: dataWords, ptrCount: ptrCount)
    }
    public func initPtrList(_ idx: Int, _ n: Int) throws -> ListBuilder {
        try checkPtr(idx)
        if n < 0 || n > 0x1FFF_FFFF { throw ProtoError(Status.errArg) }
        let at = try b.alloc(n)
        b.setPtr(ptrOff + idx, at, n * 8 + 6, 1)
        return ListBuilder(b: b, start: at, count: n, step: 1, dataWords: 0, ptrCount: 1)
    }
}

public struct ListBuilder {
    public let b: MessageBuilder
    let start: Int
    public let count: Int
    let step: Int
    let dataWords: Int
    let ptrCount: Int

    public func elem(_ i: Int) throws -> StructBuilder {
        if i < 0 || i >= count { throw ProtoError(Status.errArg) }
        let at = start + i * step
        return StructBuilder(b: b, dataOff: at, ptrOff: at + dataWords, dataWords: dataWords, ptrCount: ptrCount)
    }
    public func setData(_ i: Int, _ v: Data) throws { try elem(i).setBlob(0, v) }
    public func setText(_ i: Int, _ v: String) throws { try elem(i).setText(0, v) }
    public func setText(_ i: Int, bytes v: Data) throws { try elem(i).setText(0, bytes: v) }
}

/// Generated struct builders.
public protocol ProtoStructBuilder {
    init(_ s: StructBuilder)
}

public struct StructListBuilder<T: ProtoStructBuilder> {
    public let list: ListBuilder
    public init(_ list: ListBuilder) { self.list = list }
    public var count: Int { list.count }
    public func get(_ i: Int) throws -> T { T(try list.elem(i)) }
}
'''


SWIFT_KEYWORDS = {"associatedtype", "class", "deinit", "enum", "extension", "fileprivate", "func", "import", "init",
                  "inout", "internal", "let", "open", "operator", "private", "precedencegroup", "protocol", "public",
                  "rethrows", "static", "struct", "subscript", "typealias", "var", "break", "case", "catch",
                  "continue", "default", "defer", "do", "else", "fallthrough", "for", "guard", "if", "in", "repeat",
                  "return", "throw", "switch", "where", "while", "Any", "as", "await", "false", "is", "nil", "self",
                  "Self", "super", "throws", "true", "try", "Type", "Protocol", "some", "any"}
SWIFT_SCALAR = {"uint8": "UInt8", "uint16": "UInt16", "uint32": "UInt32", "uint64": "UInt64",
                "int32": "Int32"}
SWIFT_RD = {"uint8": "u8", "uint16": "u16", "uint32": "u32", "uint64": "u64", "int32": "i32", "enum": "u16"}
SWIFT_WR = {"uint8": "U8", "uint16": "U16", "uint32": "U32", "uint64": "U64", "int32": "I32", "enum": "U16"}


def sw_id(name):
    return f"`{name}`" if name in SWIFT_KEYWORDS else name


def sw_lower(name):
    return name[:1].lower() + name[1:]


def sw_camel(status):
    parts = status.lower().split("_")
    return parts[0] + "".join(p.capitalize() for p in parts[1:])


def sw_enum_type(model, f):
    return f.enum_name + ("?" if model.enums[f.enum_name].get("closed") else "")


def gen_swift(model, vecs):
    o = [f"""// Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py from
// proto/borg_proto_v2.capnp (file id {model.file_id}); do not edit.
//
// Zero-dependency (Foundation only) Swift 6 codec: zero-copy `Data`-backed readers, arena builders,
// standard packing, traversal and nesting limits, far pointers and UTF-8 validation. Readers, enums
// and descriptors are Sendable values; builders wrap a non-Sendable reference arena (MessageBuilder):
// build on one task, then send the finished `Data`. Blob getters return zero-copy `Data` slices whose
// startIndex is not 0.

import Foundation

public enum ProtoConstants {{
    public static let protoVersion = {model.version}
    public static let maxFramePayload = {model.max_payload}
    public static let bulkMaxPayload = {model.bulk_max}
    public static let traversalLimitWords = {model.traversal}
    public static let nestingLimit = {model.nesting}
}}
"""]
    w = o.append
    w("public enum Status {")
    for n, v in STATUS:
        w(f"    public static let {sw_camel(n)}: Int32 = {v}")
    w("}\n")
    w("public func statusName(_ status: Int32) -> String {")
    w("    switch status {")
    for n, v in STATUS:
        w(f"    case {v}: return \"{n}\"")
    w("    default: return \"ERR_UNKNOWN\"")
    w("    }")
    w("}\n")
    for e in model.enums.values():
        N = e["name"]
        if e.get("closed"):
            w("/// Closed enum: unknown values are rejected by validation.")
            w(f"public enum {N}: UInt16, Sendable, CaseIterable {{")
            for i, v in enumerate(e["values"]):
                w(f"    case {sw_id(v)} = {i}")
        else:
            w("/// Open enum: readers keep unknown values.")
            w(f"public struct {N}: RawRepresentable, Sendable, Hashable {{")
            w("    public let rawValue: UInt16")
            w("    public init(rawValue: UInt16) { self.rawValue = rawValue }")
            for i, v in enumerate(e["values"]):
                w(f"    public static let {sw_id(v)} = {N}(rawValue: {i})")
        w("}\n")
    w("public enum Kind {")
    for m in model.messages:
        w(f"    public static let {sw_id(sw_lower(m.name))} = {m.kind}")
    w("}")
    w(SW_RT)
    w("// ---- Schema descriptors -------------------------------------------------------------------\n")
    w("public enum Desc {")

    def acyclic(s, stack):
        if s.name in stack:
            raise SchemaError(f"recursive struct {s.name} is not supported")
        for f in s.fields:
            if f.struct_name:
                acyclic(model.structs[f.struct_name], stack + [s.name])
    for s in model.structs.values():
        acyclic(s, [])
        fs = desc_fields(model, s)
        w(f"    public static let {sw_id(sw_lower(s.name))} = StructDesc(name: \"{s.name}\", dataWords: {s.data_words}, "
          f"ptrCount: {s.pointers}, hasUnion: {'true' if s.disc_count else 'false'}, discOffset: {s.disc_offset}, "
          f"fields: [" + ("" if fs else "])"))
        for d in fs:
            sub = f"Desc.{sw_id(sw_lower(d['sub']))}" if d["sub"] else "nil"
            w(f"        FieldDesc(kind: {d['kind']}, flags: {d['flags']}, disc: {d['disc']}, slot: {d['slot']}, "
              f"minLen: {d['min']}, maxLen: {d['max']}, fixedLen: {d['fixed']}, maxCount: {d['count']}, "
              f"enumCount: {d['enum_count']}, sub: {sub}),")
        if fs:
            w("    ])")
    w("}\n")
    w("""public struct MessageInfo: Sendable {
    public let kind: Int
    public let name: String
    public let lane: Lane
    public let isMutating: Bool
    public let direction: Direction
    public let desc: StructDesc
}
""")
    w("/// Every message, in kind order.")
    w("public let protoMessages: [MessageInfo] = [")
    for m in model.messages:
        w(f"    MessageInfo(kind: {m.kind}, name: \"{m.name}\", lane: .{sw_id(model.lane_name(m))}, "
          f"isMutating: {'true' if m.mutating else 'false'}, "
          f"direction: .{sw_id(model.direction_values[m.direction])}, desc: Desc.{sw_id(sw_lower(m.name))}),")
    w("]\n")
    w("private let messagesByKind: [Int: MessageInfo] = Dictionary(uniqueKeysWithValues: protoMessages.map { ($0.kind, $0) })\n")
    w("public func messageInfo(_ kind: Int) -> MessageInfo? {\n    messagesByKind[kind]\n}\n")
    for s in model.structs.values():
        w(gen_swift_struct(model, s))
    return "\n".join(o) + "\n"


def gen_swift_struct(model, s):
    N = s.name
    names = {"_s", "which", "root", "decode", "messageKind", "Which", "init"}
    for f in s.fields:
        own = [f.name] + ([f"has{f.pascal}"] if f.is_ptr else []) + ([f"{f.name}Bytes"] if f.kind == "text" else [])
        for n in own:
            if n in names:
                raise SchemaError(f"{N}.{f.name}: Swift member name collision on {n}")
            names.add(n)
    o = []
    w = o.append
    b = []
    bw = b.append
    disc_off = 2 * s.disc_offset
    w(f"/// {N}" + (f": kind {s.kind}, lane {model.lane_name(s)}{', mutating' if s.mutating else ''}." if s.kind else "."))
    w(f"public struct {N}: ProtoStruct {{")
    w("    public let _s: StructReader")
    w("    public init(_ s: StructReader) { _s = s }")
    bw(f"public struct {N}Builder: ProtoStructBuilder {{")
    bw("    public let _s: StructBuilder")
    bw("    public init(_ s: StructBuilder) { _s = s }")
    if s.kind:
        w(f"    public static let messageKind = {s.kind}")
        w(f"    public static func root(_ m: ProtoMessage) -> {N} {{ {N}(m.root()) }}")
        w(f"    public static func decode(lane: Int, _ payload: Data) throws -> {N} {{\n"
          f"        {N}(try decodeFrame(kind: {s.kind}, lane: lane, payload).root())\n    }}")
        bw(f"    public static func initRoot(_ b: MessageBuilder) throws -> {N}Builder {{\n"
           f"        {N}Builder(try b.root(dataWords: {s.data_words}, ptrCount: {s.pointers}))\n    }}")
    if s.union_fields:
        w("    public enum Which {")
        for f in s.union_fields:
            w(f"        public static let {sw_id(f.name)}: UInt16 = {f.disc}")
        w("    }")
        w(f"    public var which: UInt16 {{ _s.u16({disc_off}) }}")
    for f in s.fields:
        P = f.pascal
        nm = sw_id(f.name)
        guard = f"which == {f.disc}" if f.disc is not None else None
        setdisc = f"        try _s.setU16({disc_off}, {f.disc})\n" if f.disc is not None else ""
        if not f.is_ptr:
            d = f.default_bits
            if f.kind == "bool":
                t = "Bool"
                expr = f"_s.bool({f.offset})" if not f.default else f"!_s.bool({f.offset})"
                dflt = "true" if f.default else "false"
                body = f"try _s.setBool({f.offset}, {'!v' if f.default else 'v'})"
            elif f.kind == "enum":
                t = sw_enum_type(model, f)
                raw = f"_s.u16({f.byte_offset})" + (f" ^ {d}" if d else "")
                expr = f"{f.enum_name}(rawValue: {raw})"
                dflt = f"{f.enum_name}(rawValue: {d})"
                body = f"try _s.setU16({f.byte_offset}, v.rawValue{f' ^ {d}' if d else ''})"
            else:
                t = SWIFT_SCALAR[f.kind]
                lit = str(f.default) if f.kind == "int32" else str(d)
                expr = f"_s.{SWIFT_RD[f.kind]}({f.byte_offset})" + (f" ^ {lit}" if d else "")
                dflt = lit
                body = f"try _s.set{SWIFT_WR[f.kind]}({f.byte_offset}, v{f' ^ {lit}' if d else ''})"
            if guard:
                expr = f"{guard} ? {expr} : {dflt}"
            w(f"    public var {nm}: {t} {{ {expr} }}")
            bw(f"    @discardableResult public func set{P}(_ v: {t.rstrip('?')}) throws -> {N}Builder {{\n"
               f"{setdisc}        {body}\n        return self\n    }}")
            continue
        idx = f.offset
        g = f"{guard} ? " if guard else ""
        w(f"    public var has{P}: Bool {{ {guard + ' && ' if guard else ''}_s.has({idx}) }}")
        if f.kind == "text":
            empty_str = ' : ""' if guard else ''
            w(f"    public var {nm}: String {{ {g}_s.text({idx}){empty_str} }}")
            w(f"    public var {f.name}Bytes: Data {{ {g}_s.textBytes({idx}){' : Data()' if guard else ''} }}")
            bw(f"    @discardableResult public func set{P}(_ v: String) throws -> {N}Builder {{\n"
               f"{setdisc}        try _s.setText({idx}, v)\n        return self\n    }}")
            bw(f"    @discardableResult public func set{P}(_ v: Data) throws -> {N}Builder {{\n"
               f"{setdisc}        try _s.setText({idx}, bytes: v)\n        return self\n    }}")
        elif f.kind == "data":
            w(f"    public var {nm}: Data {{ {g}_s.blob({idx}){' : Data()' if guard else ''} }}")
            bw(f"    @discardableResult public func set{P}(_ v: Data) throws -> {N}Builder {{\n"
               f"{setdisc}        try _s.setBlob({idx}, v)\n        return self\n    }}")
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            w(f"    public var {nm}: {S.name} {{ {S.name}({g}_s.child({idx}){' : .empty' if guard else ''}) }}")
            bw(f"    public func init{P}() throws -> {S.name}Builder {{\n"
               f"{setdisc}        return {S.name}Builder(try _s.initStruct({idx}, {S.data_words}, {S.pointers}))\n    }}")
        else:
            e = f.elem["kind"]
            if e == "struct":
                S = model.structs[f.elem["name"]]
                w(f"    public var {nm}: StructList<{S.name}> {{ StructList({g}_s.list({idx}){' : .empty' if guard else ''}) }}")
                bw(f"    public func init{P}(_ n: Int) throws -> StructListBuilder<{S.name}Builder> {{\n"
                   f"{setdisc}        return StructListBuilder(try _s.initStructList({idx}, n, {S.data_words}, {S.pointers}))\n    }}")
            else:
                w(f"    public var {nm}: ListReader {{ {g}_s.list({idx}){' : .empty' if guard else ''} }}")
                bw(f"    public func init{P}(_ n: Int) throws -> ListBuilder {{\n"
                   f"{setdisc}        return try _s.initPtrList({idx}, n)\n    }}")
    w("}\n")
    bw("}\n")
    return "\n".join(o + b)


SW_TEST_RT = r"""
func hex(_ s: String) -> Data {
    let u = Array(s.utf8)
    var d = Data(capacity: u.count / 2)
    var i = 0
    while i + 1 < u.count {
        d.append(UInt8(String(decoding: u[i..<(i + 2)], as: UTF8.self), radix: 16) ?? 0)
        i += 2
    }
    return d
}

func toHex(_ d: Data) -> String {
    let digits = Array("0123456789abcdef".utf8)
    var out: [UInt8] = []
    out.reserveCapacity(d.count * 2)
    for b in d {
        out.append(digits[Int(b >> 4)])
        out.append(digits[Int(b & 15)])
    }
    return String(decoding: out, as: UTF8.self)
}

/// JSON string literal, escaped exactly like Python json.dumps(ensure_ascii=False).
func js(_ s: String) -> String {
    let digits = Array("0123456789abcdef")
    var o = "\""
    for u in s.unicodeScalars {
        switch u {
        case "\"": o += "\\\""
        case "\\": o += "\\\\"
        case "\n": o += "\\n"
        case "\r": o += "\\r"
        case "\t": o += "\\t"
        case "\u{08}": o += "\\b"
        case "\u{0C}": o += "\\f"
        default:
            if u.value < 0x20 {
                o += "\\u00"
                o.append(digits[Int(u.value >> 4)])
                o.append(digits[Int(u.value & 15)])
            } else {
                o.unicodeScalars.append(u)
            }
        }
    }
    return o + "\""
}

func statusOf(_ e: Error) -> String {
    if let p = e as? ProtoError { return statusName(p.status) }
    return "ERR_UNKNOWN"
}
"""

SW_TEST_MAIN = r"""
func selfTest() -> Int32 {
    var checks = 0
    var failures = 0
    func check(_ ok: Bool, _ msg: String) {
        checks += 1
        if !ok {
            failures += 1
            print("FAIL " + msg)
        }
    }
    for v in VECTORS {
        do {
            let info = messageInfo(v.kind)!
            let lane = Int(info.lane.rawValue)
            let b = MessageBuilder()
            try v.build(b)
            let msg = try b.finish(kind: v.kind)
            let got = dumpKind(v.kind, try decodeFrame(kind: v.kind, lane: lane, msg))
            check(got == v.json, "\(v.name): dump\n got  \(got)\n want \(v.json)")
            let fixed = MessageBuilder(fixedCapacity: 1 << 17)
            try v.build(fixed)
            check(try fixed.finish(kind: v.kind) == msg, "\(v.name): fixed buffer")
            var small = "OK"
            do {
                let sb = MessageBuilder(fixedCapacity: 64)
                try v.build(sb)
                _ = try sb.finish(kind: v.kind)
            } catch {
                small = statusOf(error)
            }
            check(msg.count <= 64 ? small == "OK" : small == "ERR_BUFFER", "\(v.name): small buffer \(small)")
            let packed = try pack(msg)
            check(try unpack(packed) == msg, "\(v.name): unpack")
            check(dumpKind(v.kind, try decodeFramePacked(kind: v.kind, lane: lane, packed)) == v.json, "\(v.name): packed decode")
            var cut = 0
            while cut < msg.count {
                var rejected = false
                do {
                    _ = try decodeFrame(kind: v.kind, lane: lane, msg.prefix(cut))
                } catch {
                    rejected = statusOf(error) != "OK"
                }
                check(rejected, "\(v.name): truncated at \(cut)")
                cut += 1 + (cut >> 2)
            }
            var laneStatus = "OK"
            do {
                _ = try decodeFrame(kind: v.kind, lane: (lane + 1) & 3, msg)
            } catch {
                laneStatus = statusOf(error)
            }
            check(laneStatus == "ERR_LANE", "\(v.name): lane")
        } catch {
            check(false, "\(v.name): \(statusOf(error))")
        }
    }
    print("Swift borg_proto: \(checks) checks, \(failures) failures")
    return failures > 0 ? 1 : 0
}

func encodeMode() throws {
    var lines: [String] = []
    for v in VECTORS {
        let b = MessageBuilder()
        try v.build(b)
        let msg = try b.finish(kind: v.kind)
        lines.append("\(v.name) \(v.kind) \(toHex(msg)) \(toHex(try pack(msg)))")
    }
    print(lines.joined(separator: "\n"))
}

func decodeMode() {
    var out: [String] = []
    while let line = readLine() {
        let p = line.split(whereSeparator: { $0 == " " || $0 == "\t" || $0 == "\r" }).map(String.init)
        if p.isEmpty { continue }
        let k = Int(p[0]) ?? Int.min
        let lane = p.count > 1 ? Int(p[1]) ?? Int.min : Int.min
        let bytes = hex(p.count > 3 ? p[3] : "")
        do {
            let packed = p.count > 2 && p[2] == "1"
            let m = try packed
                ? decodeFramePacked(kind: k, lane: lane, bytes)
                : decodeFrame(kind: k, lane: lane, bytes)
            out.append("OK " + dumpKind(k, m))
        } catch {
            out.append(statusOf(error))
        }
    }
    if !out.isEmpty { print(out.joined(separator: "\n")) }
}

@main
struct TestBorgProto {
    static func main() throws {
        let mode = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : ""
        if mode == "encode" {
            try encodeMode()
        } else if mode == "decode" {
            decodeMode()
        } else {
            exit(selfTest())
        }
    }
}
"""


def sw_test_str(s):
    out = '"'
    for ch in s:
        o = ord(ch)
        if ch == '"':
            out += '\\"'
        elif ch == "\\":
            out += "\\\\"
        elif 0x20 <= o < 0x7F:
            out += ch
        else:
            out += "\\u{%x}" % o
    return out + '"'


def sw_test_literal(model, f, v):
    if f.kind == "bool":
        return "true" if v else "false"
    if f.kind == "enum":
        return f"{f.enum_name}(rawValue: {v})" + ("!" if model.enums[f.enum_name].get("closed") else "")
    return str(v)


def sw_emit_build(model, st, var, val, w, ind, names):
    by = {f.name: f for f in st.fields}
    for name, v in val.items():
        f = by[name]
        P = f.pascal
        if not f.is_ptr:
            w(f"{ind}try {var}.set{P}({sw_test_literal(model, f, v)})")
        elif f.kind == "text":
            w(f"{ind}try {var}.set{P}({sw_test_str(v)})")
        elif f.kind == "data":
            w(f"{ind}try {var}.set{P}(hex(\"{v.hex()}\"))")
        elif f.kind == "struct":
            c = names("s")
            w(f"{ind}do {{")
            w(f"{ind}    let {c} = try {var}.init{P}()")
            sw_emit_build(model, model.structs[f.struct_name], c, v, w, ind + "    ", names)
            w(f"{ind}}}")
        else:
            e = f.elem["kind"]
            lv = names("l")
            w(f"{ind}do {{")
            w(f"{ind}    let {lv} = try {var}.init{P}({len(v)})")
            for i, x in enumerate(v):
                if e == "struct":
                    c = names("e")
                    w(f"{ind}    do {{")
                    w(f"{ind}        let {c} = try {lv}.get({i})")
                    sw_emit_build(model, model.structs[f.elem["name"]], c, x, w, ind + "        ", names)
                    w(f"{ind}    }}")
                elif e == "data":
                    w(f"{ind}    try {lv}.setData({i}, hex(\"{x.hex()}\"))")
                else:
                    w(f"{ind}    try {lv}.setText({i}, {sw_test_str(x)})")
            w(f"{ind}}}")


def sw_dump_value(model, f, expr, has):
    if not f.is_ptr:
        if f.kind == "enum":
            return f"String({expr}{'!' if model.enums[f.enum_name].get('closed') else ''}.rawValue)"
        return f"String({expr})"
    if f.kind == "text":
        return f"({has} ? js({expr}) : \"null\")"
    if f.kind == "data":
        return f"({has} ? \"\\\"\" + toHex({expr}) + \"\\\"\" : \"null\")"
    if f.kind == "struct":
        return f"({has} ? dump{f.struct_name}({expr}) : \"null\")"
    e = f.elem["kind"]
    if e == "struct":
        item = f"{expr}.map {{ dump{f.elem['name']}($0) }}"
    elif e == "data":
        item = f"(0..<{expr}.count).map {{ \"\\\"\" + toHex({expr}.data($0)) + \"\\\"\" }}"
    else:
        item = f"(0..<{expr}.count).map {{ js({expr}.text($0)) }}"
    return f"({has} ? \"[\" + {item}.joined(separator: \",\") + \"]\" : \"null\")"


def gen_swift_dump(model, s):
    o = [f"func dump{s.name}(_ r: {s.name}) -> String {{", "    var out: [String] = []"]
    w = o.append
    if s.union_fields:
        w("    out.append(\"\\\"which\\\":\" + String(r.which))")
        w("    switch r.which {")
        for f in s.union_fields:
            w(f"    case {f.disc}:")
            w(f"        out.append(\"\\\"{f.name}\\\":\" + {sw_dump_value(model, f, 'r.' + sw_id(f.name), 'r.has' + f.pascal)})")
        w("    default:")
        w("        break")
        w("    }")
    for f in s.fields:
        if f.disc is None:
            w(f"    out.append(\"\\\"{f.name}\\\":\" + {sw_dump_value(model, f, 'r.' + sw_id(f.name), 'r.has' + f.pascal)})")
    w("    return \"{\" + out.joined(separator: \",\") + \"}\"")
    w("}")
    return "\n".join(o)


def gen_swift_test(model, vecs):
    o = ["// Borg Protocol v2 Swift codec tests and interop harness. GENERATED by tools/gen_capnp.py.",
         "//   ./t           self-test every vector",
         "//   ./t encode    print `name kind hex packed_hex` per vector",
         "//   ./t decode    read `kind lane packed hex` lines from stdin",
         "",
         "import Foundation",
         SW_TEST_RT]
    w = o.append
    for s in model.structs.values():
        w(gen_swift_dump(model, s))
    w("\nfunc dumpKind(_ kind: Int, _ m: ProtoMessage) -> String {\n    switch kind {")
    for m in model.messages:
        w(f"    case {m.kind}:\n        return dump{m.name}({m.name}.root(m))")
    w("    default:\n        return \"null\"\n    }\n}\n")
    w("struct Vector: Sendable {\n    let name: String\n    let kind: Int\n"
      "    let build: @Sendable (MessageBuilder) throws -> Void\n    let json: String\n}\n")
    w("let VECTORS: [Vector] = [")
    for v in vecs:
        st = model.structs[v["struct"]]
        w(f"    Vector(name: {sw_test_str(v['name'])}, kind: {v['kind']}, build: {{ b in")
        w(f"        let r = try {st.name}Builder.initRoot(b)")
        sw_emit_build(model, st, "r", v["value"], w, "        ", _Names())
        w(f"    }}, json: {sw_test_str(canonical(expected_json(model, st, v['value'])))}),")
    w("]")
    w(SW_TEST_MAIN)
    return "\n".join(o) + "\n"


# ---------------------------------------------------------------------------------------------
# Grail 0.4.0

# ---------------------------------------------------------------------------------------------
# Grail 0.4.0

GRAIL_RT = r"""
// ---- Runtime ------------------------------------------------------------------------------

pub fn status_name(s: Status) -> &static str {
    v := s.i32();
__STATUS_NAMES__    return "ERR_UNKNOWN";
}

const MAX_SEGMENTS: u64 = 64;
const K_TEXT: u64 = 1;
const K_DATA: u64 = 2;
const K_STRUCT: u64 = 3;
const K_LIST_STRUCT: u64 = 4;
const K_LIST_DATA: u64 = 5;
const K_LIST_TEXT: u64 = 6;
const K_ENUM: u64 = 7;
const F_OPTIONAL: u64 = 1;
const F_UUID_V7: u64 = 2;
const NO_DISC: u64 = 65535;

fn rd8<a>(b: &a [u8], at: u64) -> u64 {
    return b[at].u64();
}
fn rd16<a>(b: &a [u8], at: u64) -> u64 {
    return b[at].u64() | (b[at + 1].u64() << 8);
}
fn rd32<a>(b: &a [u8], at: u64) -> u64 {
    return rd16(b, at) | (rd16(b, at + 2) << 16);
}
fn rd64<a>(b: &a [u8], at: u64) -> u64 {
    return rd32(b, at) | (rd32(b, at + 4) << 32);
}

// Segment layout comes from the segment table at the front of the (already parsed) buffer, so
// every view borrows only the caller's bytes.
fn seg_count<a>(buf: &a [u8]) -> u64 {
    return rd32(buf, 0) + 1;
}
fn seg_words<a>(buf: &a [u8], seg: u64) -> u64 {
    return rd32(buf, 4 + 4 * seg);
}
fn seg_base<a>(buf: &a [u8], seg: u64) -> u64 {
    mut at: u64 = (4 * (seg_count(buf) + 1) + 7) / 8 * 8;
    for i in seg {
        at += seg_words(buf, i) * 8;
    }
    return at;
}
fn is_null<a>(buf: &a [u8], seg: u64, idx: u64) -> bool {
    return rd64(buf, seg_base(buf, seg) + idx * 8) == 0;
}

// Signed 30-bit word offset of a struct or list pointer.
fn ptr_off(lo: u64) -> i64 {
    o := (lo >> 2).i64();
    if o >= 536870912 {
        return o - 1073741824;
    }
    return o;
}

$copy struct Resolved {
    seg: u64,
    lo: u64,
    hi: u64,
    at: i64
}

// Resolves the pointer at (seg, idx), following single and double far pointers.
fn resolve<a>(buf: &a [u8], seg: u64, idx: u64) -> Status!Resolved {
    base := seg_base(buf, seg);
    lo := rd32(buf, base + idx * 8);
    hi := rd32(buf, base + idx * 8 + 4);
    if (lo & 3) != 2 {
        return Resolved { seg: seg, lo: lo, hi: hi, at: idx.i64() + 1 + ptr_off(lo) };
    }
    sid := hi;
    pad := lo >> 3;
    if sid >= seg_count(buf) {
        return Err(Status::ERR_BOUNDS);
    }
    sbase := seg_base(buf, sid);
    if (lo & 4) == 0 {
        if pad + 1 > seg_words(buf, sid) {
            return Err(Status::ERR_BOUNDS);
        }
        qlo := rd32(buf, sbase + pad * 8);
        if (qlo & 3) == 2 {
            return Err(Status::ERR_FORMAT);
        }
        return Resolved { seg: sid, lo: qlo, hi: rd32(buf, sbase + pad * 8 + 4), at: (pad + 1).i64() + ptr_off(qlo) };
    }
    if pad + 2 > seg_words(buf, sid) {
        return Err(Status::ERR_BOUNDS);
    }
    llo := rd32(buf, sbase + pad * 8);
    tlo := rd32(buf, sbase + pad * 8 + 8);
    if ((llo & 7) != 2) || ((tlo & 3) == 2) {
        return Err(Status::ERR_FORMAT);
    }
    sid2 := rd32(buf, sbase + pad * 8 + 4);
    if sid2 >= seg_count(buf) {
        return Err(Status::ERR_BOUNDS);
    }
    return Resolved { seg: sid2, lo: tlo, hi: rd32(buf, sbase + pad * 8 + 12), at: (llo >> 3).i64() };
}

fn in_bounds<a>(buf: &a [u8], seg: u64, at: i64, words: u64) -> bool {
    if at < 0 {
        return false;
    }
    w := seg_words(buf, seg);
    u := at.u64();
    return (u <= w) && (words <= w - u);
}

$copy struct ListInfo {
    seg: u64,
    base: u64,
    at: u64,
    count: u64,
    words: u64,
    es: u64,
    dw: u64,
    pc: u64
}

fn elem_bits(es: u64) -> u64 {
    if es == 0 {
        return 0;
    }
    if es == 1 {
        return 1;
    }
    return 1 << (es + 1);
}

fn list_info<a>(buf: &a [u8], r: Resolved) -> Status!ListInfo {
    es := r.hi & 7;
    count := r.hi >> 3;
    base := seg_base(buf, r.seg);
    if es == 7 {
        if !in_bounds(buf, r.seg, r.at, count + 1) {
            return Err(Status::ERR_BOUNDS);
        }
        at := r.at.u64();
        tlo := rd32(buf, base + at * 8);
        thi := rd32(buf, base + at * 8 + 4);
        if (tlo & 3) != 0 {
            return Err(Status::ERR_FORMAT);
        }
        n := tlo >> 2;
        dw := thi & 65535;
        pc := thi >> 16;
        if n * (dw + pc) > count {
            return Err(Status::ERR_BOUNDS);
        }
        return ListInfo { seg: r.seg, base: base, at: at + 1, count: n, words: count, es: es, dw: dw, pc: pc };
    }
    mut words: u64 = count;
    mut pc: u64 = 1;
    if es != 6 {
        words = (count * elem_bits(es) + 63) / 64;
        pc = 0;
    }
    if !in_bounds(buf, r.seg, r.at, words) {
        return Err(Status::ERR_BOUNDS);
    }
    return ListInfo { seg: r.seg, base: base, at: r.at.u64(), count: count, words: words, es: es, dw: 0, pc: pc };
}

// Strict UTF-8 (no overlongs, surrogates or code points above U+10FFFF).
fn utf8_ok<a>(b: &a [u8]) -> bool {
    n := b.len();
    mut i: u64 = 0;
    while i < n {
        c := b[i].u64();
        if c < 128 {
            i += 1;
            continue;
        }
        mut need: u64 = 0;
        mut lo: u64 = 128;
        mut hi: u64 = 191;
        if (c >= 194) && (c <= 223) {
            need = 1;
        } else if c == 224 {
            need = 2;
            lo = 160;
        } else if (c >= 225) && (c <= 236) {
            need = 2;
        } else if c == 237 {
            need = 2;
            hi = 159;
        } else if (c >= 238) && (c <= 239) {
            need = 2;
        } else if c == 240 {
            need = 3;
            lo = 144;
        } else if (c >= 241) && (c <= 243) {
            need = 3;
        } else if c == 244 {
            need = 3;
            hi = 143;
        } else {
            return false;
        }
        if n - i <= need {
            return false;
        }
        for k in need {
            d := b[i + 1 + k].u64();
            if k == 0 {
                if (d < lo) || (d > hi) {
                    return false;
                }
            } else if (d < 128) || (d > 191) {
                return false;
            }
        }
        i += need + 1;
    }
    return true;
}

// Validator descriptor tables (generated below).
$copy pub struct FieldDesc {
    pub kind: u64,
    pub flags: u64,
    pub disc: u64,
    pub slot: u64,
    pub min_len: u64,
    pub max_len: u64,
    pub fixed_len: u64,
    pub max_count: u64,
    pub enum_count: u64,
    pub sub: u64
}

$copy pub struct StructDesc {
    pub data_words: u64,
    pub ptr_count: u64,
    pub has_union: bool,
    pub disc_offset: u64,
    pub field_count: u64
}

fn fd(kind: u64, flags: u64, disc: u64, slot: u64, min_len: u64, max_len: u64, fixed_len: u64, max_count: u64, enum_count: u64, sub: u64) -> FieldDesc {
    return FieldDesc { kind: kind, flags: flags, disc: disc, slot: slot, min_len: min_len, max_len: max_len, fixed_len: fixed_len, max_count: max_count, enum_count: enum_count, sub: sub };
}

fn sd(data_words: u64, ptr_count: u64, has_union: bool, disc_offset: u64, field_count: u64) -> StructDesc {
    return StructDesc { data_words: data_words, ptr_count: ptr_count, has_union: has_union, disc_offset: disc_offset, field_count: field_count };
}

fn blob_required(f: FieldDesc) -> bool {
    return (f.min_len != 0) || (f.fixed_len != 0) || ((f.flags & F_UUID_V7) != 0);
}

fn check_blob<a>(f: FieldDesc, b: &a [u8], text: bool) -> Status!() {
    n := b.len();
    if (f.max_len != 0) && (n > f.max_len) {
        return Err(Status::ERR_LIMIT);
    }
    if (n < f.min_len) || ((f.fixed_len != 0) && (n != f.fixed_len)) {
        return Err(Status::ERR_VALUE);
    }
    if (f.flags & F_UUID_V7) != 0 {
        if (n != 16) || ((b[6].u64() >> 4) != 7) || ((b[8].u64() & 192) != 128) {
            return Err(Status::ERR_VALUE);
        }
    }
    if text && !utf8_ok(b) {
        return Err(Status::ERR_UTF8);
    }
    return ();
}

// A received message. Borrows the caller's bytes; never copies segments.
pub struct Message<a> {
    pub buf: &a [u8],
    pub traversal_limit_words: u64,
    pub nesting_limit: u64
}

fn validate_header(buf: &[u8]) -> Status!() {
    n := buf.len();
    if n < 8 {
        return Err(Status::ERR_TRUNCATED);
    }
    count := rd32(buf, 0) + 1;
    if count > MAX_SEGMENTS {
        return Err(Status::ERR_LIMIT);
    }
    header := (4 * (count + 1) + 7) / 8 * 8;
    if n < header {
        return Err(Status::ERR_TRUNCATED);
    }
    mut total: u64 = header;
    for i in count {
        words := rd32(buf, 4 + 4 * i);
        if total + words * 8 > n {
            return Err(Status::ERR_TRUNCATED);
        }
        total += words * 8;
    }
    if total != n {
        return Err(Status::ERR_FORMAT);
    }
    if rd32(buf, 4) == 0 {
        return Err(Status::ERR_BOUNDS);
    }
    return ();
}

impl<a> Message<a> {
    // Parses the standard segment table (no copy).
    pub fn parse(buf: &a [u8]) -> Status!Message<a> {
        validate_header(buf)?;
        return Message { buf: buf, traversal_limit_words: TRAVERSAL_LIMIT_WORDS, nesting_limit: NESTING_LIMIT };
    }

    pub fn segments(&self) -> u64 {
        return seg_count(self.buf);
    }

    pub fn words(&self, seg: u64) -> u64 {
        return seg_words(self.buf, seg);
    }

    pub fn root(&self) -> Struct<a> {
        top := Struct { buf: self.buf, seg: 0, base: seg_base(self.buf, 0), data: 0, ptrs: 0, data_words: 0, ptr_count: 1 };
        return top.read_struct(0);
    }

    // Validates the whole reachable message against descriptor `desc` (bounds, limits, schema).
    pub fn validate(&self, desc: u64) -> Status!() {
        mut w := Walk { buf: self.buf, nesting: self.nesting_limit, left: self.traversal_limit_words };
        return w.walk_struct(0, 0, desc, 0);
    }
}

struct Walk<a> {
    buf: &a [u8],
    nesting: u64,
    left: u64
}

impl<a> Walk<a> {
    fn spend(&mut self, words: u64) -> Status!() {
        if words > self.left {
            return Err(Status::ERR_TRAVERSAL);
        }
        self.left -= words;
        return ();
    }

    fn any(&mut self, seg: u64, idx: u64, depth: u64) -> Status!() {
        if is_null(self.buf, seg, idx) {
            return ();
        }
        if depth >= self.nesting {
            return Err(Status::ERR_NESTING);
        }
        r := resolve(self.buf, seg, idx)?;
        kind := r.lo & 3;
        if kind == 0 {
            dw := r.hi & 65535;
            pc := r.hi >> 16;
            if !in_bounds(self.buf, r.seg, r.at, dw + pc) {
                return Err(Status::ERR_BOUNDS);
            }
            self.spend(dw + pc)?;
            at := r.at.u64();
            for i in pc {
                self.any(r.seg, at + dw + i, depth + 1)?;
            }
            return ();
        }
        if kind != 1 {
            return Err(Status::ERR_FORMAT);
        }
        li := list_info(self.buf, r)?;
        per := li.dw + li.pc;
        mut cost: u64 = li.words;
        if li.es == 7 {
            cost = li.words + 1;
            if per == 0 {
                cost += li.count;
            }
        } else if li.es == 0 {
            cost = li.count;
        }
        self.spend(cost)?;
        if li.es < 6 {
            return ();
        }
        for i in li.count {
            for p in li.pc {
                self.any(li.seg, li.at + i * per + li.dw + p, depth + 1)?;
            }
        }
        return ();
    }

    fn blob(&mut self, seg: u64, idx: u64, f: FieldDesc, text: bool, depth: u64) -> Status!() {
        if is_null(self.buf, seg, idx) {
            if (f.flags & F_OPTIONAL) != 0 {
                return ();
            }
            if blob_required(f) {
                return Err(Status::ERR_VALUE);
            }
            return ();
        }
        if depth >= self.nesting {
            return Err(Status::ERR_NESTING);
        }
        r := resolve(self.buf, seg, idx)?;
        if ((r.lo & 3) != 1) || ((r.hi & 7) != 2) {
            return Err(Status::ERR_FORMAT);
        }
        li := list_info(self.buf, r)?;
        self.spend(li.words)?;
        start := li.base + li.at * 8;
        mut end: u64 = start + li.count;
        if text {
            if (li.count == 0) || (self.buf[end - 1] != 0) {
                return Err(Status::ERR_FORMAT);
            }
            end -= 1;
        }
        return check_blob(f, self.buf[start..end], text);
    }

    fn walk_struct(&mut self, seg: u64, idx: u64, d: u64, depth: u64) -> Status!() {
        if is_null(self.buf, seg, idx) {
            return self.body(0, 0, 0, 0, d, depth);
        }
        if depth >= self.nesting {
            return Err(Status::ERR_NESTING);
        }
        r := resolve(self.buf, seg, idx)?;
        if (r.lo & 3) != 0 {
            return Err(Status::ERR_FORMAT);
        }
        dw := r.hi & 65535;
        pc := r.hi >> 16;
        if !in_bounds(self.buf, r.seg, r.at, dw + pc) {
            return Err(Status::ERR_BOUNDS);
        }
        self.spend(dw + pc)?;
        return self.body(r.seg, r.at.u64(), dw, pc, d, depth + 1);
    }

    fn list(&mut self, seg: u64, idx: u64, f: FieldDesc, depth: u64) -> Status!() {
        if is_null(self.buf, seg, idx) {
            return ();
        }
        if depth >= self.nesting {
            return Err(Status::ERR_NESTING);
        }
        r := resolve(self.buf, seg, idx)?;
        if (r.lo & 3) != 1 {
            return Err(Status::ERR_FORMAT);
        }
        es := r.hi & 7;
        mut want: u64 = 6;
        if f.kind == K_LIST_STRUCT {
            want = 7;
        }
        if es != want {
            return Err(Status::ERR_FORMAT);
        }
        li := list_info(self.buf, r)?;
        if li.count > f.max_count {
            return Err(Status::ERR_LIMIT);
        }
        per := li.dw + li.pc;
        mut cost: u64 = li.words;
        if es == 7 {
            cost = li.words + 1;
            if per == 0 {
                cost += li.count;
            }
        }
        self.spend(cost)?;
        for i in li.count {
            at := li.at + i * per;
            if f.kind == K_LIST_STRUCT {
                self.body(li.seg, at, li.dw, li.pc, f.sub, depth + 1)?;
            } else {
                self.blob(li.seg, at, f, f.kind == K_LIST_TEXT, depth + 1)?;
            }
        }
        return ();
    }

    fn body(&mut self, seg: u64, data: u64, dw: u64, pc: u64, d: u64, depth: u64) -> Status!() {
        sdesc := struct_desc(d);
        s := Struct { buf: self.buf, seg: seg, base: seg_base(self.buf, seg), data: data, ptrs: data + dw, data_words: dw, ptr_count: pc };
        mut which: u64 = NO_DISC;
        if sdesc.has_union {
            which = s.read_u16(2 * sdesc.disc_offset);
        }
        for k in sdesc.field_count {
            f := field_desc(d, k);
            if (f.disc != NO_DISC) && (f.disc != which) {
                continue;
            }
            if f.kind == K_ENUM {
                if s.read_u16(2 * f.slot) >= f.enum_count {
                    return Err(Status::ERR_VALUE);
                }
                continue;
            }
            if f.slot >= pc {
                if (f.kind == K_TEXT) || (f.kind == K_DATA) {
                    if ((f.flags & F_OPTIONAL) == 0) && blob_required(f) {
                        return Err(Status::ERR_VALUE);
                    }
                } else if f.kind == K_STRUCT {
                    self.body(0, 0, 0, 0, f.sub, depth)?;
                }
                continue;
            }
            at := data + dw + f.slot;
            if f.kind == K_TEXT {
                self.blob(seg, at, f, true, depth)?;
            } else if f.kind == K_DATA {
                self.blob(seg, at, f, false, depth)?;
            } else if f.kind == K_STRUCT {
                self.walk_struct(seg, at, f.sub, depth)?;
            } else {
                self.list(seg, at, f, depth)?;
            }
        }
        for i in pc {
            if !claimed(d, sdesc.field_count, which, i) {
                self.any(seg, data + dw + i, depth)?;
            }
        }
        return ();
    }
}

// Whether pointer slot `i` belongs to a schema field active under discriminant `which`.
fn claimed(d: u64, count: u64, which: u64, i: u64) -> bool {
    for k in count {
        f := field_desc(d, k);
        if ((f.disc == NO_DISC) || (f.disc == which)) && (f.kind != K_ENUM) && (f.slot == i) {
            return true;
        }
    }
    return false;
}

// Zero-copy struct view. Accessors are bounds-checked and return defaults on malformed input.
pub struct Struct<a> {
    buf: &a [u8],
    pub seg: u64,
    base: u64,
    pub data: u64,
    pub ptrs: u64,
    pub data_words: u64,
    pub ptr_count: u64
}

impl<a> Struct<a> {
    pub fn empty_bytes(&self) -> &a [u8] {
        return self.buf[0..0];
    }
    pub fn empty(&self) -> Struct<a> {
        return Struct { buf: self.buf, seg: 0, base: 0, data: 0, ptrs: 0, data_words: 0, ptr_count: 0 };
    }
    fn at(&self, off: u64) -> u64 {
        return self.base + self.data * 8 + off;
    }
    pub fn read_u8(&self, off: u64) -> u64 {
        if off + 1 > self.data_words * 8 {
            return 0;
        }
        return rd8(self.buf, self.at(off));
    }
    pub fn read_u16(&self, off: u64) -> u64 {
        if off + 2 > self.data_words * 8 {
            return 0;
        }
        return rd16(self.buf, self.at(off));
    }
    pub fn read_u32(&self, off: u64) -> u64 {
        if off + 4 > self.data_words * 8 {
            return 0;
        }
        return rd32(self.buf, self.at(off));
    }
    pub fn read_u64(&self, off: u64) -> u64 {
        if off + 8 > self.data_words * 8 {
            return 0;
        }
        return rd64(self.buf, self.at(off));
    }
    pub fn read_bool(&self, bit: u64) -> bool {
        return ((self.read_u8(bit >> 3) >> (bit & 7)) & 1) == 1;
    }
    pub fn has(&self, idx: u64) -> bool {
        return (idx < self.ptr_count) && (rd64(self.buf, self.base + (self.ptrs + idx) * 8) != 0);
    }
    fn list_ptr(&self, idx: u64) -> ListInfo? {
        if !self.has(idx) {
            return None;
        }
        r := resolve(self.buf, self.seg, self.ptrs + idx) ?? return None;
        if (r.lo & 3) != 1 {
            return None;
        }
        li := list_info(self.buf, r) ?? return None;
        return Some(li);
    }
    // Zero-copy view of a Data (or Text, including its NUL) field.
    pub fn data_bytes(&self, idx: u64) -> &a [u8] {
        li := self.list_ptr(idx) ?? return self.buf[0..0];
        if li.es != 2 {
            return self.buf[0..0];
        }
        start := li.base + li.at * 8;
        return self.buf[start..start + li.count];
    }
    // Zero-copy UTF-8 bytes of a Text field (without the NUL).
    pub fn text_bytes(&self, idx: u64) -> &a [u8] {
        b := self.data_bytes(idx);
        n := b.len();
        if (n == 0) || (b[n - 1] != 0) {
            return self.buf[0..0];
        }
        return b[0..n - 1];
    }
    pub fn text(&self, idx: u64) -> &a str {
        return self.text_bytes(idx).to_str() ?? "";
    }
    pub fn read_struct(&self, idx: u64) -> Struct<a> {
        if !self.has(idx) {
            return self.empty();
        }
        r := resolve(self.buf, self.seg, self.ptrs + idx) ?? return self.empty();
        if (r.lo & 3) != 0 {
            return self.empty();
        }
        dw := r.hi & 65535;
        pc := r.hi >> 16;
        if !in_bounds(self.buf, r.seg, r.at, dw + pc) {
            return self.empty();
        }
        at := r.at.u64();
        return Struct { buf: self.buf, seg: r.seg, base: seg_base(self.buf, r.seg), data: at, ptrs: at + dw, data_words: dw, ptr_count: pc };
    }
    pub fn read_list(&self, idx: u64) -> List<a> {
        li := self.list_ptr(idx) ?? return List { buf: self.buf, seg: 0, base: 0, start: 0, length: 0, step: 0, data_words: 0, ptr_count: 0 };
        if (li.es != 6) && (li.es != 7) {
            return List { buf: self.buf, seg: 0, base: 0, start: 0, length: 0, step: 0, data_words: 0, ptr_count: 0 };
        }
        return List { buf: self.buf, seg: li.seg, base: li.base, start: li.at, length: li.count, step: li.dw + li.pc, data_words: li.dw, ptr_count: li.pc };
    }
}

// Zero-copy list view; element i is a struct (a pointer list is viewed as 1-pointer structs).
pub struct List<a> {
    buf: &a [u8],
    pub seg: u64,
    base: u64,
    pub start: u64,
    pub length: u64,
    pub step: u64,
    pub data_words: u64,
    pub ptr_count: u64
}

impl<a> List<a> {
    pub fn len(&self) -> u64 {
        return self.length;
    }
    pub fn elem(&self, i: u64) -> Struct<a> {
        if i >= self.length {
            return Struct { buf: self.buf, seg: 0, base: 0, data: 0, ptrs: 0, data_words: 0, ptr_count: 0 };
        }
        at := self.start + i * self.step;
        return Struct { buf: self.buf, seg: self.seg, base: self.base, data: at, ptrs: at + self.data_words, data_words: self.data_words, ptr_count: self.ptr_count };
    }
    pub fn data(&self, i: u64) -> &a [u8] {
        return self.elem(i).data_bytes(0);
    }
    pub fn text_bytes(&self, i: u64) -> &a [u8] {
        return self.elem(i).text_bytes(0);
    }
    pub fn text(&self, i: u64) -> &a str {
        return self.elem(i).text(0);
    }
}

// ---- Frames -------------------------------------------------------------------------------

pub fn frame_check(kind: u64, lane: u64, len: u64) -> Status!() {
    info := message_info(kind) ?? return Err(Status::ERR_KIND);
    if lane != info.lane.u8().u64() {
        return Err(Status::ERR_LANE);
    }
    if len > MAX_FRAME_PAYLOAD {
        return Err(Status::ERR_LIMIT);
    }
    if (lane == BULK_LANE) && (len > BULK_MAX_PAYLOAD) {
        return Err(Status::ERR_LIMIT);
    }
    return ();
}

fn check_message(bytes: &[u8], desc: u64) -> Status!() {
    validate_header(bytes)?;
    mut w := Walk { buf: bytes, nesting: NESTING_LIMIT, left: TRAVERSAL_LIMIT_WORDS };
    return w.walk_struct(0, 0, desc, 0);
}

// Checks kind/lane/size, parses and validates a frame body; returns the zero-copy message.
pub fn decode_frame<a>(kind: u64, lane: u64, bytes: &a [u8]) -> Status!Message<a> {
    frame_check(kind, lane, bytes.len())?;
    info := message_info(kind) ?? return Err(Status::ERR_KIND);
    m := Message::parse(bytes)?;
    m.validate(info.desc)?;
    return m;
}

// Same for a standard packed frame body, unpacked into at most `max_unpacked` bytes. Returns
// the validated unpacked bytes; view them with `Message::parse` (or `S::root`).
pub fn decode_frame_packed<a>(kind: u64, lane: u64, packed: &a [u8], max_unpacked: u64) -> Status![]u8 {
    frame_check(kind, lane, packed.len())?;
    info := message_info(kind) ?? return Err(Status::ERR_KIND);
    out := unpack(packed, max_unpacked)?;
    check_message(out[..], info.desc)?;
    return out;
}

// ---- Packing ------------------------------------------------------------------------------

fn zero_word<a>(b: &a [u8], i: u64) -> bool {
    for k in 8 {
        if b[i + k] != 0 {
            return false;
        }
    }
    return true;
}

pub fn pack<a>(input: &a [u8]) -> Status![]u8 {
    n := input.len();
    if (n % 8) != 0 {
        return Err(Status::ERR_ARG);
    }
    mut out := []u8();
    mut i: u64 = 0;
    while i < n {
        tag_at := out.len();
        out.push(0);
        mut tag: u64 = 0;
        for k in 8 {
            c := input[i + k];
            if c != 0 {
                tag = tag | (1 << k);
                out.push(c);
            }
        }
        out[tag_at] = tag.wrap_u8();
        i += 8;
        if tag == 0 {
            mut run: u64 = 0;
            while (run < 255) && (i < n) && zero_word(input, i) {
                run += 1;
                i += 8;
            }
            out.push(run.wrap_u8());
        } else if tag == 255 {
            start := i;
            mut run: u64 = 0;
            while (run < 255) && (i < n) {
                mut zeros: u64 = 0;
                for k in 8 {
                    if input[i + k] == 0 {
                        zeros += 1;
                    }
                }
                if zeros >= 2 {
                    break;
                }
                run += 1;
                i += 8;
            }
            out.push(run.wrap_u8());
            for k in i - start {
                out.push(input[start + k]);
            }
        }
    }
    return out;
}

pub fn unpack<a>(input: &a [u8], max_len: u64) -> Status![]u8 {
    n := input.len();
    mut out := []u8();
    mut i: u64 = 0;
    while i < n {
        tag := input[i].u64();
        i += 1;
        if out.len() + 8 > max_len {
            return Err(Status::ERR_LIMIT);
        }
        for k in 8 {
            if ((tag >> k) & 1) != 0 {
                if i >= n {
                    return Err(Status::ERR_PACKED);
                }
                out.push(input[i]);
                i += 1;
            } else {
                out.push(0);
            }
        }
        if (tag == 0) || (tag == 255) {
            if i >= n {
                return Err(Status::ERR_PACKED);
            }
            run := input[i].u64() * 8;
            i += 1;
            if out.len() + run > max_len {
                return Err(Status::ERR_LIMIT);
            }
            if tag == 0 {
                for k in run {
                    out.push(0);
                }
            } else {
                if n - i < run {
                    return Err(Status::ERR_PACKED);
                }
                for k in run {
                    out.push(input[i + k]);
                }
                i += run;
            }
        }
    }
    return out;
}

// ---- Building -----------------------------------------------------------------------------

// Single-segment builder over a growable arena; word 0 of the segment is the root pointer.
pub struct Builder {
    buf: []u8,
    pub used: u64
}

impl Builder {
    pub fn new() -> Builder {
        mut buf := []u8();
        for i in 256 {
            buf.push(0);
        }
        return Builder { buf: buf, used: 8 };
    }

    // Allocates zeroed words; returns their segment word index.
    pub fn alloc(&mut self, words: u64) -> Status!u64 {
        if words > 536870911 {
            return Err(Status::ERR_BUFFER);
        }
        need := self.used + words * 8;
        if need > self.buf.len() {
            mut cap: u64 = self.buf.len() * 2;
            while cap < need {
                cap = cap * 2;
            }
            while self.buf.len() < cap {
                self.buf.push(0);
            }
        }
        at := (self.used - 8) / 8;
        mut i: u64 = self.used;
        while i < need {
            self.buf[i] = 0;
            i += 1;
        }
        self.used = need;
        return at;
    }

    fn put8(&mut self, at: u64, v: u64) {
        self.buf[at] = v.wrap_u8();
    }
    fn put16(&mut self, at: u64, v: u64) {
        self.put8(at, v);
        self.put8(at + 1, v >> 8);
    }
    fn put32(&mut self, at: u64, v: u64) {
        self.put16(at, v);
        self.put16(at + 2, v >> 16);
    }
    fn put64(&mut self, at: u64, v: u64) {
        self.put32(at, v);
        self.put32(at + 4, v >> 32);
    }

    // Writes a struct (type 0) or list (type 1) pointer at word `at` to word `target`.
    pub fn set_ptr(&mut self, at: u64, target: u64, hi: u64, ty: u64) {
        off := target.i64() - at.i64() - 1;
        self.put32(8 + at * 8, ((off.wrap_u32().u64() << 2) & 4294967295) | ty);
        self.put32(12 + at * 8, hi & 4294967295);
    }

    pub fn root(&mut self, data_words: u64, ptr_count: u64) -> Status!StructBuilder {
        if self.used != 8 {
            return Err(Status::ERR_ARG);
        }
        self.alloc(1)?;
        top := StructBuilder { data: 0, ptrs: 0, data_words: 0, ptr_count: 1 };
        return top.init_struct(self, 0, data_words, ptr_count);
    }

    // Writes the segment table and validates the message as `kind`; then `bytes()` is the frame.
    pub fn finish(&mut self, kind: u64) -> Status!() {
        info := message_info(kind) ?? return Err(Status::ERR_KIND);
        if self.used <= 8 {
            return Err(Status::ERR_ARG);
        }
        self.put32(0, 0);
        self.put32(4, (self.used - 8) / 8);
        check_message(self.buf[0..self.used], info.desc)?;
        if self.used > MAX_FRAME_PAYLOAD {
            return Err(Status::ERR_LIMIT);
        }
        if (info.lane.u8().u64() == BULK_LANE) && (self.used > BULK_MAX_PAYLOAD) {
            return Err(Status::ERR_LIMIT);
        }
        return ();
    }

    // The encoded message (segment table included) written so far.
    pub fn bytes(&self) -> &[u8] {
        return self.buf[0..self.used];
    }
}

// Position of a struct being built inside a `Builder` arena (plain data; pass the arena to setters).
$copy pub struct StructBuilder {
    pub data: u64,
    pub ptrs: u64,
    pub data_words: u64,
    pub ptr_count: u64
}

impl StructBuilder {
    fn off(&self, off: u64, n: u64) -> Status!u64 {
        if off + n > self.data_words * 8 {
            return Err(Status::ERR_ARG);
        }
        return 8 + self.data * 8 + off;
    }
    pub fn set_u8(&self, b: &mut Builder, off: u64, v: u64) -> Status!() {
        at := self.off(off, 1)?;
        b.put8(at, v);
        return ();
    }
    pub fn set_u16(&self, b: &mut Builder, off: u64, v: u64) -> Status!() {
        at := self.off(off, 2)?;
        b.put16(at, v);
        return ();
    }
    pub fn set_u32(&self, b: &mut Builder, off: u64, v: u64) -> Status!() {
        at := self.off(off, 4)?;
        b.put32(at, v);
        return ();
    }
    pub fn set_u64(&self, b: &mut Builder, off: u64, v: u64) -> Status!() {
        at := self.off(off, 8)?;
        b.put64(at, v);
        return ();
    }
    pub fn set_bool(&self, b: &mut Builder, bit: u64, v: bool) -> Status!() {
        at := self.off(bit >> 3, 1)?;
        mask: u64 = 1 << (bit & 7);
        old := b.buf[at].u64();
        mut nv: u64 = old & (255 ^ mask);
        if v {
            nv = old | mask;
        }
        b.put8(at, nv);
        return ();
    }
    fn check_ptr(&self, idx: u64) -> Status!() {
        if idx >= self.ptr_count {
            return Err(Status::ERR_ARG);
        }
        return ();
    }
    pub fn set_data(&self, b: &mut Builder, idx: u64, v: &[u8]) -> Status!() {
        return self.blob(b, idx, v, false);
    }
    // Text is taken as bytes; `finish` rejects invalid UTF-8.
    pub fn set_text(&self, b: &mut Builder, idx: u64, v: &[u8]) -> Status!() {
        return self.blob(b, idx, v, true);
    }
    fn blob(&self, b: &mut Builder, idx: u64, v: &[u8], text: bool) -> Status!() {
        self.check_ptr(idx)?;
        mut n: u64 = v.len();
        if text {
            n += 1;
        }
        at := b.alloc((n + 7) / 8)?;
        for i in v.len() {
            b.buf[8 + at * 8 + i] = v[i];
        }
        b.set_ptr(self.ptrs + idx, at, n * 8 + 2, 1);
        return ();
    }
    pub fn init_struct(&self, b: &mut Builder, idx: u64, data_words: u64, ptr_count: u64) -> Status!StructBuilder {
        self.check_ptr(idx)?;
        at := b.alloc(data_words + ptr_count)?;
        mut target: u64 = at;
        if (data_words + ptr_count) == 0 {
            target = self.ptrs + idx;
        }
        b.set_ptr(self.ptrs + idx, target, data_words | (ptr_count << 16), 0);
        return StructBuilder { data: at, ptrs: at + data_words, data_words: data_words, ptr_count: ptr_count };
    }
    pub fn init_struct_list(&self, b: &mut Builder, idx: u64, n: u64, data_words: u64, ptr_count: u64) -> Status!ListBuilder {
        self.check_ptr(idx)?;
        if n > 536870911 {
            return Err(Status::ERR_ARG);
        }
        words := n * (data_words + ptr_count);
        if words > 536870911 {
            return Err(Status::ERR_ARG);
        }
        at := b.alloc(words + 1)?;
        b.put32(8 + at * 8, n << 2);
        b.put32(12 + at * 8, data_words | (ptr_count << 16));
        b.set_ptr(self.ptrs + idx, at, words * 8 + 7, 1);
        return ListBuilder { start: at + 1, length: n, step: data_words + ptr_count, data_words: data_words, ptr_count: ptr_count };
    }
    pub fn init_ptr_list(&self, b: &mut Builder, idx: u64, n: u64) -> Status!ListBuilder {
        self.check_ptr(idx)?;
        if n > 536870911 {
            return Err(Status::ERR_ARG);
        }
        at := b.alloc(n)?;
        b.set_ptr(self.ptrs + idx, at, n * 8 + 6, 1);
        return ListBuilder { start: at, length: n, step: 1, data_words: 0, ptr_count: 1 };
    }
}

$copy pub struct ListBuilder {
    pub start: u64,
    pub length: u64,
    pub step: u64,
    pub data_words: u64,
    pub ptr_count: u64
}

impl ListBuilder {
    pub fn len(&self) -> u64 {
        return self.length;
    }
    pub fn elem(&self, i: u64) -> Status!StructBuilder {
        if i >= self.length {
            return Err(Status::ERR_ARG);
        }
        at := self.start + i * self.step;
        return StructBuilder { data: at, ptrs: at + self.data_words, data_words: self.data_words, ptr_count: self.ptr_count };
    }
    pub fn set_data(&self, b: &mut Builder, i: u64, v: &[u8]) -> Status!() {
        e := self.elem(i)?;
        return e.set_data(b, 0, v);
    }
    pub fn set_text(&self, b: &mut Builder, i: u64, v: &[u8]) -> Status!() {
        e := self.elem(i)?;
        return e.set_text(b, 0, v);
    }
}
"""

GRAIL_SCALAR = {"bool": "bool", "uint8": "u8", "uint16": "u16", "uint32": "u32", "uint64": "u64", "int32": "i32"}


def grail_enum_type(model, f):
    return "u16" if model.enums[f.enum_name].get("closed") else f.enum_name


def grail_enum_value(model, ename, i):
    e = model.enums[ename]
    if e.get("closed"):
        return f"{ename}::{pascal(e['values'][i])}"
    return f"{ename}({upper(ename)}_{upper(e['values'][i])})"


def grail_scalar_type(model, f):
    return grail_enum_type(model, f) if f.kind == "enum" else GRAIL_SCALAR[f.kind]


def grail_default(model, f):
    if f.kind == "bool":
        return "true" if f.default else "false"
    if f.kind == "enum" and not model.enums[f.enum_name].get("closed"):
        return f"{f.enum_name}({f.default})"
    return str(f.default)


def grail_desc_ids(model):
    return {name: i for i, name in enumerate(model.structs)}


def gen_grail(model, vecs):
    ids = grail_desc_ids(model)
    reserved = {"Message", "Struct", "List", "Builder", "StructBuilder", "ListBuilder", "Walk", "Resolved", "ListInfo",
                "FieldDesc", "StructDesc", "MessageInfo", "FrameHeader", "Status", "Kind"}
    listed = list_struct_types(model)
    names = set(model.structs) | {n + "Builder" for n in model.structs} | set(model.enums)
    names |= {n + "List" for n in listed} | {n + "ListBuilder" for n in listed}
    if names & reserved or len(names) != len(model.structs) * 2 + len(model.enums) + len(listed) * 2:
        raise SchemaError("Grail: schema names collide with runtime names")
    o = [f"""// Borg Protocol v2 Cap'n Proto codec. GENERATED by tools/gen_capnp.py from
// proto/borg_proto_v2.capnp (file id {model.file_id}); do not edit.
//
// Zero-dependency Grail 0.4.0 module: zero-copy readers over `&[u8]`, arena builders writing
// `u8[]`, standard packing, traversal and nesting limits, far pointers and UTF-8 validation.
module borg_proto;
use strings;

pub const PROTO_VERSION: u64 = {model.version};
pub const MAX_FRAME_PAYLOAD: u64 = {model.max_payload};
pub const BULK_MAX_PAYLOAD: u64 = {model.bulk_max};
pub const TRAVERSAL_LIMIT_WORDS: u64 = {model.traversal};
pub const NESTING_LIMIT: u64 = {model.nesting};
pub const DEFAULT_MAX_UNPACKED: u64 = 262144;
const BULK_LANE: u64 = {model.lanes.index("l3Bulk")};
"""]
    w = o.append
    w("pub enum Status: i32 {")
    w(",\n".join(f"    {n} = {v}" for n, v in STATUS))
    w("}\n")
    for e in model.enums.values():
        n = e["name"]
        if e.get("closed"):
            if len(e["values"]) > 256:
                raise SchemaError(f"{n}: closed enums must fit u8")
            w(f"// Closed enum.\npub enum {n}: u8 {{")
            w(",\n".join(f"    {pascal(v)} = {i}" for i, v in enumerate(e["values"])))
            w("}\n")
        else:
            w(f"// Open enum: readers keep unknown values.\n$copy pub distinct {n} = u16;")
            for i, v in enumerate(e["values"]):
                w(f"pub const {upper(n)}_{upper(v)}: u16 = {i};")
            w("")
    w("pub enum Kind: u8 {")
    w(",\n".join(f"    {m.name} = {m.kind}" for m in model.messages))
    w("}\n")
    w("""// Mirrors BorgFrameHeader in native/borg_crypto/borg_crypto.h (16 bytes, no padding).
pub $c struct FrameHeader {
    pub seq: u64,
    pub stream_id: u16,
    pub payload_len: u16,
    pub flags: u8,
    pub lane: u8,
    pub kind: u8,
    pub version: u8
}""")
    w(GRAIL_RT.replace("__STATUS_NAMES__", "".join(
        f"    if v == {v} {{\n        return \"{n}\";\n    }}\n" for n, v in STATUS)))
    w("// ---- Schema descriptors -------------------------------------------------------------------\n")
    for s in model.structs.values():
        w(f"pub const DESC_{s.upper}: u64 = {ids[s.name]};")
    w("\nfn struct_desc(d: u64) -> StructDesc {")
    for s in model.structs.values():
        w(f"    if d == {ids[s.name]} {{\n        return sd({s.data_words}, {s.pointers}, {'true' if s.disc_count else 'false'}, "
          f"{s.disc_offset}, {len(desc_fields(model, s))});\n    }}")
    w("    return sd(0, 0, false, 0, 0);\n}\n")
    w("fn field_desc(d: u64, k: u64) -> FieldDesc {")
    for s in model.structs.values():
        fs = desc_fields(model, s)
        if not fs:
            continue
        w(f"    if d == {ids[s.name]} {{")
        for k, d in enumerate(fs):
            sub = ids[d["sub"]] if d["sub"] else 0
            w(f"        if k == {k} {{\n            return fd({d['kind']}, {d['flags']}, {d['disc']}, {d['slot']}, {d['min']}, "
              f"{d['max']}, {d['fixed']}, {d['count']}, {d['enum_count']}, {sub});\n        }}")
        w("    }")
    w("    return fd(0, 0, 0, 0, 0, 0, 0, 0, 0, 0);\n}\n")
    w("""pub struct MessageInfo {
    pub kind: Kind,
    pub name: &static str,
    pub lane: Lane,
    pub mutating: bool,
    pub direction: Direction,
    pub desc: u64
}

pub fn message_info(kind: u64) -> MessageInfo? {""")
    for m in model.messages:
        w(f"    if kind == {m.kind} {{\n        return Some(MessageInfo {{ kind: Kind::{m.name}, name: \"{m.name}\", "
          f"lane: {grail_enum_value(model, 'Lane', m.lane)}, mutating: {'true' if m.mutating else 'false'}, "
          f"direction: {grail_enum_value(model, 'Direction', m.direction)}, desc: DESC_{m.upper} }});\n    }}")
    w("    return None;\n}\n")
    for n in listed:
        w(f"""pub struct {n}List<a> {{
    pub l: List<a>
}}

impl<a> {n}List<a> {{
    pub fn len(&self) -> u64 {{
        return self.l.length;
    }}
    pub fn get(&self, i: u64) -> {n}<a> {{
        return {n} {{ s: self.l.elem(i) }};
    }}
}}

$copy pub struct {n}ListBuilder {{
    pub l: ListBuilder
}}

impl {n}ListBuilder {{
    pub fn len(&self) -> u64 {{
        return self.l.length;
    }}
    pub fn get(&self, i: u64) -> Status!{n}Builder {{
        e := self.l.elem(i)?;
        return {n}Builder {{ s: e }};
    }}
}}
""")
    for s in model.structs.values():
        w(gen_grail_struct(model, s))
    return "\n".join(o) + "\n"


def gen_grail_struct(model, s):
    N = s.name
    o = []
    w = o.append
    b = []
    bw = b.append
    rnames = ["s", "root", "decode", "which"]
    bnames = ["s", "init_root"]
    dpos = 2 * s.disc_offset
    for f in s.union_fields:
        w(f"pub const {s.upper}_WHICH_{upper(f.name)}: u16 = {f.disc};")
    if s.union_fields:
        w("")
    w(f"// {N}" + (f": kind {s.kind}, lane {model.lane_name(s)}{', mutating' if s.mutating else ''}." if s.kind else "."))
    w(f"pub struct {N}<a> {{\n    pub s: Struct<a>\n}}\n")
    w(f"impl<a> {N}<a> {{")
    if s.kind:
        w(f"    pub fn root(m: &Message<a>) -> {N}<a> {{\n        return {N} {{ s: m.root() }};\n    }}")
        w(f"    pub fn decode(lane: u64, bytes: &a [u8]) -> Status!{N}<a> {{\n"
          f"        m := decode_frame(Kind::{N}.u8().u64(), lane, bytes)?;\n        return {N} {{ s: m.root() }};\n    }}")
    if s.union_fields:
        w(f"    pub fn which(&self) -> u16 {{\n        return self.s.read_u16({dpos}).wrap_u16();\n    }}")
    bw(f"$copy pub struct {N}Builder {{\n    pub s: StructBuilder\n}}\n")
    bw(f"impl {N}Builder {{")
    if s.kind:
        bw(f"    pub fn init_root(b: &mut Builder) -> Status!{N}Builder {{\n        r := b.root({s.data_words}, {s.pointers})?;\n"
           f"        return {N}Builder {{ s: r }};\n    }}")
    for f in s.fields:
        n = f.snake
        guard = f"        if self.which() != {f.disc} {{\n            return @DFLT@;\n        }}\n" if f.disc is not None else ""
        setdisc = f"        self.s.set_u16(b, {dpos}, {f.disc})?;\n" if f.disc is not None else ""
        if not f.is_ptr:
            t = grail_scalar_type(model, f)
            d = f.default_bits
            x = f" ^ {d}" if d else ""
            bo = f.byte_offset
            if f.kind == "bool":
                get = f"{'!' if f.default else ''}self.s.read_bool({f.offset})"
                put = f"self.s.set_bool(b, {f.offset}, {'!v' if f.default else 'v'})"
            elif f.kind == "uint64":
                get = f"self.s.read_u64({bo}){x}"
                put = f"self.s.set_u64(b, {bo}, v{x})"
            elif f.kind == "int32":
                get = f"(self.s.read_u32({bo}){x}).wrap_i32()" if d else f"self.s.read_u32({bo}).wrap_i32()"
                put = f"self.s.set_u32(b, {bo}, v.wrap_u32().u64(){x})"
            elif f.kind == "enum":
                raw = f"(self.s.read_u16({bo}){x}).wrap_u16()" if d else f"self.s.read_u16({bo}).wrap_u16()"
                if t == "u16":
                    get = raw
                    put = f"self.s.set_u16(b, {bo}, v.u64(){x})"
                else:
                    get = f"{t}({raw})"
                    put = f"self.s.set_u16(b, {bo}, v.u16().u64(){x})"
            else:
                get = f"(self.s.read_{t}({bo}){x}).wrap_{t}()" if d else f"self.s.read_{t}({bo}).wrap_{t}()"
                put = f"self.s.set_{t}(b, {bo}, v.u64(){x})"
            w(f"    pub fn {n}(&self) -> {t} {{\n{guard.replace('@DFLT@', grail_default(model, f))}        return {get};\n    }}")
            bw(f"    pub fn set_{n}(&self, b: &mut Builder, v: {t}) -> Status!() {{\n{setdisc}        return {put};\n    }}")
            rnames.append(n)
            bnames.append("set_" + n)
            continue
        idx = f.offset
        has = f"self.s.has({idx})" if f.disc is None else f"(self.which() == {f.disc}) && self.s.has({idx})"
        w(f"    pub fn has_{n}(&self) -> bool {{\n        return {has};\n    }}")
        rnames += [n, "has_" + n]
        if f.kind == "text":
            w(f"    pub fn {n}(&self) -> &a str {{\n{guard.replace('@DFLT@', chr(34) * 2)}        return self.s.text({idx});\n    }}")
            w(f"    pub fn {n}_bytes(&self) -> &a [u8] {{\n{guard.replace('@DFLT@', 'self.s.empty_bytes()')}        return self.s.text_bytes({idx});\n    }}")
            bw(f"    pub fn set_{n}(&self, b: &mut Builder, v: &[u8]) -> Status!() {{\n{setdisc}        return self.s.set_text(b, {idx}, v);\n    }}")
            rnames.append(n + "_bytes")
            bnames.append("set_" + n)
        elif f.kind == "data":
            w(f"    pub fn {n}(&self) -> &a [u8] {{\n{guard.replace('@DFLT@', 'self.s.empty_bytes()')}        return self.s.data_bytes({idx});\n    }}")
            bw(f"    pub fn set_{n}(&self, b: &mut Builder, v: &[u8]) -> Status!() {{\n{setdisc}        return self.s.set_data(b, {idx}, v);\n    }}")
            bnames.append("set_" + n)
        elif f.kind == "struct":
            S = model.structs[f.struct_name]
            w(f"    pub fn {n}(&self) -> {S.name}<a> {{\n{guard.replace('@DFLT@', S.name + ' { s: self.s.empty() }')}"
              f"        return {S.name} {{ s: self.s.read_struct({idx}) }};\n    }}")
            bw(f"    pub fn init_{n}(&self, b: &mut Builder) -> Status!{S.name}Builder {{\n{setdisc}"
               f"        c := self.s.init_struct(b, {idx}, {S.data_words}, {S.pointers})?;\n        return {S.name}Builder {{ s: c }};\n    }}")
            bnames.append("init_" + n)
        else:
            if f.elem["kind"] == "struct":
                S = model.structs[f.elem["name"]]
                w(f"    pub fn {n}(&self) -> {S.name}List<a> {{\n        return {S.name}List {{ l: self.s.read_list({idx}) }};\n    }}")
                bw(f"    pub fn init_{n}(&self, b: &mut Builder, n: u64) -> Status!{S.name}ListBuilder {{\n{setdisc}"
                   f"        l := self.s.init_struct_list(b, {idx}, n, {S.data_words}, {S.pointers})?;\n"
                   f"        return {S.name}ListBuilder {{ l: l }};\n    }}")
            else:
                w(f"    pub fn {n}(&self) -> List<a> {{\n        return self.s.read_list({idx});\n    }}")
                bw(f"    pub fn init_{n}(&self, b: &mut Builder, n: u64) -> Status!ListBuilder {{\n{setdisc}"
                   f"        return self.s.init_ptr_list(b, {idx}, n);\n    }}")
            bnames.append("init_" + n)
    if len(set(rnames)) != len(rnames) or len(set(bnames)) != len(bnames):
        raise SchemaError(f"{N}: Grail accessor names collide")
    w("}\n")
    bw("}\n")
    return "\n".join(o + b)





# ---------------------------------------------------------------------------------------------

def generate(model):
    vecs = samples(model)
    files = {
        "proto/schema_layout.json": dump_layout(model.layout),
        "proto/gen/c/borg_proto.h": gen_c_header(model),
        "proto/gen/c/borg_proto.c": gen_c_source(model),
        "proto/gen/c/test_borg_proto.c": gen_c_test(model, vecs),
    }
    for name, fn in GENERATORS:
        files[name] = fn(model, vecs)
    return files


GENERATORS = []

GENERATORS += [("proto/gen/ts/borg_proto.ts", gen_ts), ("proto/gen/ts/test_borg_proto.ts", gen_ts_test)]
GENERATORS.append(("proto/gen/kotlin/BorgProto.kt", gen_kotlin))
GENERATORS.append(("proto/gen/kotlin/TestBorgProto.kt", gen_kt_test))
GENERATORS.append(("proto/gen/swift/BorgProto.swift", gen_swift))
GENERATORS.append(("proto/gen/swift/TestBorgProto.swift", gen_swift_test))
GENERATORS.append(("proto/gen/grail/proto.grl", gen_grail))



def main(argv):
    check = "--check" in argv
    if have_capnp():
        layout = extract_layout()
        if check and LAYOUT.exists() and json.loads(LAYOUT.read_text()) != layout:
            print("proto/schema_layout.json is stale against libcapnp", file=sys.stderr)
    else:
        if not check:
            print("regenerating needs libcapnp: uv run --with pycapnp python3 tools/gen_capnp.py", file=sys.stderr)
            return 2
        layout = json.loads(LAYOUT.read_text())
    files = generate(Model(layout))
    stale = []
    for rel, text in files.items():
        p = ROOT / rel
        if p.exists() and p.read_text() == text:
            continue
        if check:
            stale.append(rel)
        else:
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text)
            print(f"wrote {rel}")
    if stale:
        print("stale generated files: " + ", ".join(stale), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
