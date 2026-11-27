#!/usr/bin/env python3
"""Touch Plus render model for snail-vrclient: alignment fit and bake.

Source: WebXR Input Profiles `meta-quest-touch-plus-v2` (MIT), committed under
`assets/rendermodels/touch_plus/{left,right}.glb`.

Subcommands
-----------
fit   Development only (needs numpy and a local SteamVR install). Rigid ICP of the
      WebXR `controller_mesh` against SteamVR's `oculus_quest_plus_controller_<side>_body.obj`
      (which lives in the OpenVR device frame, i.e. `/pose/raw`). Prints the
      `GLTF_TO_RAW` constants to paste below. The SteamVR files are Valve's and are
      only read locally, never committed.

        python3 tools/rendermodels/touch_plus_model.py fit \\
            --steamvr ~/.local/share/Steam/steamapps/common/SteamVR

bake  Stdlib only, deterministic. Writes `touch_plus_<side>.snailrm` next to the GLBs:
      one mesh per component in the raw frame at rest, the animation pivots taken from
      the WebXR `*_pressed_{min,max,value}` nodes, and the base color texture as RGBA8.

        python3 tools/rendermodels/touch_plus_model.py bake

`.snailrm` v1 layout (little-endian), parsed by `crates/snail-vrclient/src/render_models.rs`:

    header     magic b"SNRM", version u32, tex_w u16, tex_h u16, component_count u32
    component  name [u8; 32] (NUL padded), vertex_count u32, index_count u32,
               response_count u32,
               response[response_count]:
                   source u32, pivot [f32; 12] (3x4 row-major, raw <- pivot frame),
                   min/max/rest: translation [f32; 3] + rotation quat [f32; 4] (x, y, z, w)
               vertex[vertex_count]: position [f32; 3], normal [f32; 3], uv [f32; 2]
               index u16[index_count], zero padded to a multiple of 4 bytes
    texture    RGBA8 [tex_w * tex_h * 4], first row = v 0 (glTF convention, kept as-is),
               alpha forced to 255 (the material is OPAQUE)

A response moves the component as `pivot · L(value) · L(rest)⁻¹ · pivot⁻¹`, where
`L(value)` lerps translation and slerps rotation between min and max (the WebXR
motion-controllers rule). Responses are listed from the outermost node inwards and
compose in that order.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import struct
import sys
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
ASSET_DIR = REPO / "assets" / "rendermodels" / "touch_plus"
SIDES = ("left", "right")

MAGIC = b"SNRM"
VERSION = 1

# Response sources (mirrored by `render_models::ResponseSource` in snail-vrclient).
SRC_TRIGGER = 1  # trigger value 0..1
SRC_SQUEEZE = 2  # grip value 0..1
SRC_THUMBSTICK_CLICK = 3  # thumbstick click 0/1
SRC_THUMBSTICK_X = 4  # WebXR xAxis, value = (x + 1) / 2, +x = right
SRC_THUMBSTICK_Y = 5  # WebXR yAxis, value = (y + 1) / 2, +y = down (OpenVR y negated)
SRC_BUTTON_X = 6
SRC_BUTTON_Y = 7
SRC_BUTTON_A = 8
SRC_BUTTON_B = 9

RESPONSE_SOURCES = {
    "xr_standard_trigger_pressed": SRC_TRIGGER,
    "xr_standard_squeeze_pressed": SRC_SQUEEZE,
    "xr_standard_thumbstick_pressed": SRC_THUMBSTICK_CLICK,
    "xr_standard_thumbstick_xaxis_pressed": SRC_THUMBSTICK_X,
    "xr_standard_thumbstick_yaxis_pressed": SRC_THUMBSTICK_Y,
    "x_button_pressed": SRC_BUTTON_X,
    "y_button_pressed": SRC_BUTTON_Y,
    "a_button_pressed": SRC_BUTTON_A,
    "b_button_pressed": SRC_BUTTON_B,
}

# OpenVR component name -> glTF mesh node name. Names follow SteamVR's
# `oculus_quest_plus_controller_*` render models.
COMPONENTS = {
    "left": [
        ("body", "controller_mesh"),
        ("trigger", "trigger"),
        ("button_grip", "squeeze"),
        ("thumbstick", "thumbstick"),
        ("button_x", "x_button"),
        ("button_y", "y_button"),
    ],
    "right": [
        ("body", "controller_mesh"),
        ("trigger", "trigger"),
        ("button_grip", "squeeze"),
        ("thumbstick", "thumbstick"),
        ("button_a", "a_button"),
        ("button_b", "b_button"),
    ],
}

# glTF root frame -> OpenVR device frame (/pose/raw), 3x4 row-major.
# Produced by `fit` (2026-11-24): joint body-to-body rigid ICP of both hands against
# SteamVR's `oculus_quest_plus_controller_<side>_body.obj`, mirror-symmetric in X.
# Symmetric mean distance 1.88 mm per hand; SteamVR->glTF mean/p95 1.7/3.5 mm.
# See docs/plans/TOUCH_PLUS_RENDER_MODEL_PLAN.md §3.
GLTF_TO_RAW = {
    "left": (
        (0.9993547, 0.0358715, 0.0018590, 0.0042856),
        (-0.0357466, 0.9982819, -0.0464256, -0.0029551),
        (-0.0035211, 0.0463292, 0.9989200, 0.0730783),
    ),
    "right": (
        (0.9993547, -0.0358715, -0.0018590, -0.0042856),
        (0.0357466, 0.9982819, -0.0464256, -0.0029551),
        (0.0035211, 0.0463292, 0.9989200, 0.0730783),
    ),
}

# --------------------------------------------------------------------------- math


def quat_to_mat3(q):
    x, y, z, w = q
    n = math.sqrt(x * x + y * y + z * z + w * w)
    if n == 0.0:
        raise ValueError("zero-length quaternion")
    x, y, z, w = x / n, y / n, z / n, w / n
    return [
        [1 - 2 * (y * y + z * z), 2 * (x * y - z * w), 2 * (x * z + y * w)],
        [2 * (x * y + z * w), 1 - 2 * (x * x + z * z), 2 * (y * z - x * w)],
        [2 * (x * z - y * w), 2 * (y * z + x * w), 1 - 2 * (x * x + y * y)],
    ]


def trs(t=(0.0, 0.0, 0.0), q=(0.0, 0.0, 0.0, 1.0), s=(1.0, 1.0, 1.0)):
    r = quat_to_mat3(q)
    return [
        [r[0][0] * s[0], r[0][1] * s[1], r[0][2] * s[2], t[0]],
        [r[1][0] * s[0], r[1][1] * s[1], r[1][2] * s[2], t[1]],
        [r[2][0] * s[0], r[2][1] * s[1], r[2][2] * s[2], t[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]


def mat_mul(a, b):
    return [[sum(a[i][k] * b[k][j] for k in range(4)) for j in range(4)] for i in range(4)]


def mat_from_3x4(m):
    return [list(m[0]), list(m[1]), list(m[2]), [0.0, 0.0, 0.0, 1.0]]


def xform_point(m, p):
    return [m[i][0] * p[0] + m[i][1] * p[1] + m[i][2] * p[2] + m[i][3] for i in range(3)]


def xform_dir(m, v):
    return [m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2] for i in range(3)]


def normalize(v):
    n = math.sqrt(sum(c * c for c in v))
    if n == 0.0:
        raise ValueError("zero-length normal")
    return [c / n for c in v]


def column_scales(m):
    return [math.sqrt(sum(m[r][c] ** 2 for r in range(3))) for c in range(3)]


def assert_rigid(m, what, tol=1e-4):
    for i in range(3):
        for j in range(3):
            dot = sum(m[r][i] * m[r][j] for r in range(3))
            want = 1.0 if i == j else 0.0
            if abs(dot - want) > tol:
                raise ValueError(f"{what} is not rigid (column scales {column_scales(m)})")
    det = (
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    )
    if abs(det - 1.0) > tol:
        raise ValueError(f"{what} is not a proper rigid transform (det={det})")


# --------------------------------------------------------------------------- glTF


class Glb:
    def __init__(self, path: Path):
        data = path.read_bytes()
        magic, version, length = struct.unpack_from("<4sII", data, 0)
        if magic != b"glTF" or version != 2 or length != len(data):
            raise ValueError(f"{path}: not a glTF 2.0 binary")
        json_len, json_type = struct.unpack_from("<II", data, 12)
        if json_type != 0x4E4F534A:
            raise ValueError(f"{path}: first chunk is not JSON")
        self.json = json.loads(data[20 : 20 + json_len])
        bin_off = 20 + json_len
        bin_len, bin_type = struct.unpack_from("<II", data, bin_off)
        if bin_type != 0x004E4942:
            raise ValueError(f"{path}: second chunk is not BIN")
        self.bin = data[bin_off + 8 : bin_off + 8 + bin_len]
        self.nodes = self.json["nodes"]
        self.parent = {}
        for i, node in enumerate(self.nodes):
            for c in node.get("children", []):
                self.parent[c] = i
        self.by_name = {}
        for i, node in enumerate(self.nodes):
            name = node.get("name")
            if name is None:
                continue
            if name in self.by_name:
                raise ValueError(f"{path}: duplicate node name {name!r}")
            self.by_name[name] = i

    def local(self, i):
        node = self.nodes[i]
        if "matrix" in node:
            raise ValueError("matrix nodes are not supported")
        return trs(node.get("translation", (0, 0, 0)), node.get("rotation", (0, 0, 0, 1)), node.get("scale", (1, 1, 1)))

    def world(self, i):
        m = self.local(i)
        while i in self.parent:
            i = self.parent[i]
            m = mat_mul(self.local(i), m)
        return m

    def ancestors(self, i):
        """Ancestors of node `i`, outermost first (excluding `i`)."""
        out = []
        while i in self.parent:
            i = self.parent[i]
            out.append(i)
        return out[::-1]

    def view_bytes(self, view_index):
        view = self.json["bufferViews"][view_index]
        off = view.get("byteOffset", 0)
        return self.bin[off : off + view["byteLength"]], view.get("byteStride")

    def accessor(self, index):
        acc = self.json["accessors"][index]
        if acc.get("sparse"):
            raise ValueError("sparse accessors are not supported")
        comp = {5121: "B", 5123: "H", 5125: "I", 5126: "f"}[acc["componentType"]]
        ncomp = {"SCALAR": 1, "VEC2": 2, "VEC3": 3, "VEC4": 4}[acc["type"]]
        raw, stride = self.view_bytes(acc["bufferView"])
        fmt = "<" + comp * ncomp
        size = struct.calcsize(fmt)
        stride = stride or size
        base = acc.get("byteOffset", 0)
        out = [struct.unpack_from(fmt, raw, base + k * stride) for k in range(acc["count"])]
        if acc.get("normalized"):
            raise ValueError("normalized accessors are not supported")
        return out

    def mesh_primitive(self, node_index):
        node = self.nodes[node_index]
        prims = self.json["meshes"][node["mesh"]]["primitives"]
        if len(prims) != 1:
            raise ValueError(f"node {node.get('name')!r}: expected one primitive")
        p = prims[0]
        if p.get("mode", 4) != 4:
            raise ValueError("only triangle lists are supported")
        pos = self.accessor(p["attributes"]["POSITION"])
        nrm = self.accessor(p["attributes"]["NORMAL"])
        uv = self.accessor(p["attributes"]["TEXCOORD_0"])
        idx = [v[0] for v in self.accessor(p["indices"])]
        return pos, nrm, uv, idx

    def base_color_png(self):
        mats = self.json["materials"]
        if len(mats) != 1:
            raise ValueError("expected a single material")
        tex = self.json["textures"][mats[0]["pbrMetallicRoughness"]["baseColorTexture"]["index"]]
        img = self.json["images"][tex["source"]]
        if img.get("mimeType") != "image/png":
            raise ValueError("base color texture must be PNG")
        data, _ = self.view_bytes(img["bufferView"])
        return data, mats[0].get("alphaMode", "OPAQUE")


# --------------------------------------------------------------------------- PNG


def decode_png_rgba(png: bytes):
    if png[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("not a PNG")
    pos = 8
    idat = bytearray()
    header = None
    while pos < len(png):
        length, ctype = struct.unpack_from(">I4s", png, pos)
        body = png[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            header = struct.unpack(">IIBBBBB", body)
        elif ctype == b"IDAT":
            idat += body
        elif ctype == b"IEND":
            break
    if header is None:
        raise ValueError("PNG missing IHDR chunk")
    width, height, depth, color, _, _, interlace = header
    if depth != 8 or interlace != 0 or color not in (2, 6):
        raise ValueError(f"unsupported PNG (depth {depth}, color {color}, interlace {interlace})")
    bpp = 4 if color == 6 else 3
    stride = width * bpp
    raw = zlib.decompress(bytes(idat))
    if len(raw) != height * (stride + 1):
        raise ValueError(f"unexpected PNG data length {len(raw)} != {height * (stride + 1)}")
    out = bytearray(width * height * 4)
    prev = bytearray(stride)
    for y in range(height):
        ftype = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)])
        if ftype == 1:
            for i in range(bpp, stride):
                line[i] = (line[i] + line[i - bpp]) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                left = line[i - bpp] if i >= bpp else 0
                line[i] = (line[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                a = line[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pred = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                line[i] = (line[i] + pred) & 0xFF
        elif ftype != 0:
            raise ValueError(f"bad PNG filter {ftype}")
        row = y * width * 4
        if bpp == 4:
            out[row : row + width * 4] = line
        else:
            for x in range(width):
                out[row + x * 4 : row + x * 4 + 3] = line[x * 3 : x * 3 + 3]
                out[row + x * 4 + 3] = 255
        prev = line
    return width, height, bytes(out)


# --------------------------------------------------------------------------- bake


def node_trs(glb: Glb, i):
    node = glb.nodes[i]
    if any(abs(s - 1.0) > 1e-6 for s in node.get("scale", (1, 1, 1))):
        raise ValueError(f"animated node {node.get('name')!r} has scale")
    t = [float(c) for c in node.get("translation", (0.0, 0.0, 0.0))]
    q = [float(c) for c in node.get("rotation", (0.0, 0.0, 0.0, 1.0))]
    n = math.sqrt(sum(c * c for c in q))
    if n == 0.0:
        raise ValueError(f"animated node {node.get('name')!r} has zero-length quaternion")
    return t + [c / n for c in q]


def bake_component(glb: Glb, to_raw, mesh_node_name):
    mesh_index = glb.by_name[mesh_node_name]
    responses = []
    for anc in glb.ancestors(mesh_index):
        name = glb.nodes[anc].get("name", "")
        if not name.endswith("_value"):
            continue
        base = name[: -len("_value")]
        source = RESPONSE_SOURCES[base]
        parent = glb.parent.get(anc)
        parent_world = glb.world(parent) if parent is not None else trs()
        pivot = mat_mul(to_raw, parent_world)
        assert_rigid(pivot, f"pivot of {name}")
        responses.append(
            (
                source,
                pivot,
                node_trs(glb, glb.by_name[base + "_min"]),
                node_trs(glb, glb.by_name[base + "_max"]),
                node_trs(glb, anc),
            )
        )

    world = mat_mul(to_raw, glb.world(mesh_index))
    scales = column_scales(world)
    if max(scales) - min(scales) > 1e-6 * max(scales):
        raise ValueError(f"{mesh_node_name}: non-uniform scale {scales}")
    pos, nrm, uv, idx = glb.mesh_primitive(mesh_index)
    if not (len(pos) == len(nrm) == len(uv)):
        raise ValueError(f"{mesh_node_name}: mismatched vertex attribute counts")
    if len(pos) > 0xFFFF:
        raise ValueError(f"{mesh_node_name}: too many vertices for u16 indices")
    if not idx or len(idx) % 3 or max(idx) >= len(pos):
        raise ValueError(f"{mesh_node_name}: bad index buffer")
    verts = []
    for p, n, t in zip(pos, nrm, uv):
        verts.append((xform_point(world, p), normalize(xform_dir(world, n)), [t[0], t[1]]))
    return verts, idx, responses


def pack_component(name, verts, idx, responses):
    out = bytearray()
    enc = name.encode("ascii")
    if len(enc) >= 32:
        raise ValueError(f"component name too long: {name}")
    out += enc.ljust(32, b"\0")
    out += struct.pack("<III", len(verts), len(idx), len(responses))
    for source, pivot, lo, hi, rest in responses:
        out += struct.pack("<I", source)
        out += struct.pack("<12f", *(pivot[r][c] for r in range(3) for c in range(4)))
        out += struct.pack("<7f", *lo) + struct.pack("<7f", *hi) + struct.pack("<7f", *rest)
    for p, n, t in verts:
        out += struct.pack("<8f", *p, *n, *t)
    out += struct.pack(f"<{len(idx)}H", *idx)
    out += b"\0" * (-len(out) % 4)
    return bytes(out)


def bake(args):
    for side in SIDES:
        if GLTF_TO_RAW[side] is None:
            sys.exit(f"GLTF_TO_RAW[{side!r}] is not set: run `fit` first and paste its output")
        glb = Glb(ASSET_DIR / f"{side}.glb")
        to_raw = mat_from_3x4(GLTF_TO_RAW[side])
        assert_rigid(to_raw, f"GLTF_TO_RAW[{side}]")
        png, alpha_mode = glb.base_color_png()
        tex_w, tex_h, texels = decode_png_rgba(png)
        if alpha_mode != "OPAQUE":
            sys.exit(f"{side}: alphaMode {alpha_mode} is not supported")
        # glTF OPAQUE ignores alpha; the PNG's alpha channel carries unrelated data
        # (50..255 over the controller), so make it explicit for OpenVR consumers.
        texels = bytearray(texels)
        texels[3::4] = b"\xff" * (tex_w * tex_h)
        texels = bytes(texels)
        comps = COMPONENTS[side]
        blob = bytearray(struct.pack("<4sIHHI", MAGIC, VERSION, tex_w, tex_h, len(comps)))
        summary = []
        for comp_name, node_name in comps:
            verts, idx, responses = bake_component(glb, to_raw, node_name)
            blob += pack_component(comp_name, verts, idx, responses)
            summary.append(f"{comp_name}: {len(verts)} v / {len(idx) // 3} t / {len(responses)} resp")
        blob += texels
        out = ASSET_DIR / f"touch_plus_{side}.snailrm"
        out.write_bytes(blob)
        digest = hashlib.sha256(blob).hexdigest()
        print(f"{out.relative_to(REPO)}: {len(blob)} bytes, sha256 {digest}")
        print(f"  texture {tex_w}x{tex_h}; " + "; ".join(summary))


# --------------------------------------------------------------------------- fit


def read_obj_mesh(path: Path):
    verts, faces = [], []
    for line in path.read_text().splitlines():
        if line.startswith("v "):
            verts.append([float(c) for c in line.split()[1:4]])
        elif line.startswith("f "):
            ids = [int(tok.split("/")[0]) - 1 for tok in line.split()[1:]]
            for k in range(1, len(ids) - 1):
                faces.append((ids[0], ids[k], ids[k + 1]))
    return verts, faces


def fit(args):
    import numpy as np

    rng = np.random.default_rng(1234)

    def sample_surface(verts, faces, count):
        v = np.asarray(verts, dtype=np.float64)
        f = np.asarray(faces, dtype=np.int64)
        a, b, c = v[f[:, 0]], v[f[:, 1]], v[f[:, 2]]
        area = 0.5 * np.linalg.norm(np.cross(b - a, c - a), axis=1)
        pick = rng.choice(len(f), size=count, p=area / area.sum())
        r1 = np.sqrt(rng.random(count))[:, None]
        r2 = rng.random(count)[:, None]
        return (1 - r1) * a[pick] + r1 * (1 - r2) * b[pick] + r1 * r2 * c[pick]

    def nearest(src, dst):
        # |a - b|² = |a|² + |b|² - 2 a·b, chunked; float64 keeps sub-µm precision.
        dst_sq = (dst * dst).sum(1)
        idx = np.empty(len(src), dtype=np.int64)
        dist = np.empty(len(src))
        for s in range(0, len(src), 2048):
            chunk = src[s : s + 2048]
            d2 = (chunk * chunk).sum(1)[:, None] + dst_sq[None, :] - 2.0 * chunk @ dst.T
            j = d2.argmin(1)
            idx[s : s + 2048] = j
            dist[s : s + 2048] = np.sqrt(np.maximum(d2[np.arange(len(chunk)), j], 0.0))
        return idx, dist

    def kabsch(a, b):
        ca, cb = a.mean(0), b.mean(0)
        u, _, vt = np.linalg.svd((a - ca).T @ (b - cb))
        d = -1.0 if np.linalg.det(vt.T @ u.T) < 0.0 else 1.0
        r = vt.T @ np.diag([1.0, 1.0, d]) @ u.T
        return r, cb - r @ ca

    def rot(axis, deg):
        a = math.radians(deg)
        c, s = math.cos(a), math.sin(a)
        if axis == "x":
            return np.array([[1, 0, 0], [0, c, -s], [0, s, c]])
        if axis == "y":
            return np.array([[c, 0, s], [0, 1, 0], [-s, 0, c]])
        return np.array([[c, -s, 0], [s, c, 0], [0, 0, 1]])

    rendermodels = Path(args.steamvr).expanduser() / "resources" / "rendermodels"
    mirror = np.diag([-1.0, 1.0, 1.0])

    # Sample both hands; the right hand is mirrored into the left so a single rigid
    # transform is fitted to both and T_right = M · T_left · M holds by construction.
    clouds = {}
    grip_r = None
    for side in SIDES:
        glb = Glb(ASSET_DIR / f"{side}.glb")
        body = glb.by_name["controller_mesh"]
        world = glb.world(body)
        pos, _, _, idx = glb.mesh_primitive(body)
        src_v = [xform_point(world, p) for p in pos]
        src_f = [tuple(idx[k : k + 3]) for k in range(0, len(idx), 3)]
        name = f"oculus_quest_plus_controller_{side}"
        meta = json.loads((rendermodels / name / f"{name}.json").read_text())
        local = meta["components"]["body"].get("component_local", {})
        if any(local.get("origin", [0, 0, 0])) or any(local.get("rotate_xyz", [0, 0, 0])):
            sys.exit(f"{name}: body component_local is not identity: {local}")
        dst_v, dst_f = read_obj_mesh(rendermodels / name / f"{name}_body.obj")
        m = mirror if side == "right" else np.eye(3)
        clouds[side] = {
            "src": sample_surface(src_v, src_f, args.samples) @ m,
            "dst": sample_surface(dst_v, dst_f, args.samples * 2) @ m,
            "src_check": sample_surface(src_v, src_f, args.samples) @ m,
            "dst_check": sample_surface(dst_v, dst_f, args.samples) @ m,
        }
        if side == "left":
            g = meta["components"]["openxr_grip"]["component_local"]["rotate_xyz"]
            grip_r = rot("x", g[0]) @ rot("y", g[1]) @ rot("z", g[2])

    def joined(key, limit=None):
        return np.concatenate([clouds[s][key][:limit] for s in SIDES])

    def icp(r, t, iterations, limit_src=None, limit_dst=None):
        prev = None
        pairs = [(clouds[s]["src"][:limit_src], clouds[s]["dst"][:limit_dst]) for s in SIDES]
        for _ in range(iterations):
            moved_all, target_all, dist_all = [], [], []
            for src_pts, dst_pts in pairs:  # match within the same hand only
                moved = src_pts @ r.T + t
                nn, dist = nearest(moved, dst_pts)
                moved_all.append(moved)
                target_all.append(dst_pts[nn])
                dist_all.append(dist)
            moved, target, dist = (np.concatenate(x) for x in (moved_all, target_all, dist_all))
            keep = dist <= np.percentile(dist, 95)  # trim outliers (seams, menu button)
            dr, dt = kabsch(moved[keep], target[keep])
            r, t = dr @ r, dr @ t + dt
            err = dist.mean()
            if prev is not None and abs(prev - err) < 1e-9:
                break
            prev = err
        return r, t

    def evaluate(r, t, side):
        moved = clouds[side]["src_check"] @ r.T + t
        fwd = nearest(moved, clouds[side]["dst_check"])[1]
        back = nearest(clouds[side]["dst_check"], moved)[1]
        return fwd, back

    def score_of(r, t):
        total = 0.0
        for side in SIDES:
            fwd, back = evaluate(r, t, side)
            total += 0.25 * (fwd.mean() + back.mean())
        return total

    # Starting guesses: identity orientation and the OpenXR grip frame, each with a few
    # tilts, translated so the centroids match. Coarse pass on a subsample, then refine
    # the three best.
    starts = [rot(axis, deg) @ base for base in (np.eye(3), grip_r) for axis in "xyz" for deg in (-20, 0, 20)]
    src_all, dst_all = joined("src"), joined("dst")
    coarse = []
    for r0 in starts:
        t0 = dst_all.mean(0) - (src_all @ r0.T).mean(0)
        r, t = icp(r0, t0, 30, limit_src=300, limit_dst=750)
        coarse.append((score_of(r, t), r, t))
    coarse.sort(key=lambda c: c[0])
    best = None
    for _, r, t in coarse[:3]:
        r, t = icp(r, t, args.iterations)
        score = score_of(r, t)
        if best is None or score < best[0]:
            best = (score, r, t)
    _, r, t = best

    angle = math.degrees(math.acos(max(-1.0, min(1.0, (np.trace(r) - 1) / 2))))
    print(f"# left-hand frame: rotation {angle:.2f} deg, translation {np.round(t * 1e3, 2).tolist()} mm")
    for side in SIDES:
        fwd, back = evaluate(r, t, side)
        print(f"# {side}: symmetric mean {0.5 * (fwd.mean() + back.mean()) * 1e3:.2f} mm, "
              f"glTF->SteamVR mean/p95 {fwd.mean() * 1e3:.2f}/{np.percentile(fwd, 95) * 1e3:.2f} mm, "
              f"SteamVR->glTF mean/p95 {back.mean() * 1e3:.2f}/{np.percentile(back, 95) * 1e3:.2f} mm")
        if args.outliers:
            moved = clouds[side]["src_check"] @ r.T + t
            far = moved[fwd > np.percentile(fwd, 95)] @ (mirror if side == "right" else np.eye(3))
            print(f"#   glTF points beyond p95 (raw, mm): centroid {np.round(far.mean(0) * 1e3, 1).tolist()}, "
                  f"min {np.round(far.min(0) * 1e3, 1).tolist()}, max {np.round(far.max(0) * 1e3, 1).tolist()}")

    results = {"left": (r, t), "right": (mirror @ r @ mirror, mirror @ t)}
    print("GLTF_TO_RAW = {")
    for side in SIDES:
        rs, ts = results[side]
        print(f'    "{side}": (')
        for i in range(3):
            print(f"        ({rs[i, 0]:.7f}, {rs[i, 1]:.7f}, {rs[i, 2]:.7f}, {ts[i]:.7f}),")
        print("    ),")
    print("}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="cmd", required=True)
    p_fit = sub.add_parser("fit", help="ICP against a local SteamVR install (dev only, needs numpy)")
    p_fit.add_argument("--steamvr", required=True, help="SteamVR install directory")
    p_fit.add_argument("--samples", type=int, default=3000)
    p_fit.add_argument("--iterations", type=int, default=60)
    p_fit.add_argument("--outliers", action="store_true", help="describe where the worst matches are")
    sub.add_parser("bake", help="write touch_plus_<side>.snailrm (stdlib only)")
    args = parser.parse_args()
    {"fit": fit, "bake": bake}[args.cmd](args)


if __name__ == "__main__":
    main()
