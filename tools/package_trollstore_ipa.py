#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
《病みつきヤンデレハーレム！》Godot 4.3 + Rust GDExtension iOS (TrollStore) 打包与验真工具。

子命令：
1. export-pck    : 调用 Godot 4.3 --headless --export-pack "iOS" 导出 .pck 并严格校验内部条目
2. prepare-shell : 从 xcodebuild 产出的 .app 打包干净的 Shell.zip（锁横屏、去垃圾与 _CodeSignature、保 0755）
3. package       : 将最新 .pck 注入 Shell.zip/.app，反写母包，按需 ldid 重签并输出 TrollStore .ipa（0755）
4. verify-ipa    : 跨平台全项硬校验 .ipa（纯 arm64 Mach-O、0755、24-bit 无 Alpha 源图标、同名 .pck 零 .dat/.a 泄漏、
                   Info.plist 三键+双向横屏、三大 TrollStore 权限），落盘 reports/ipa_report.json
"""

from __future__ import annotations

import argparse
import json
import os
import plistlib
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent

# PCK 与 IPA 中严禁混入的版权资产与桌面/构建垃圾扩展名
FORBIDDEN_PCK_SUFFIXES = (
    ".dat",
    ".mg2",
    ".am2",
    ".mal",
    ".sdt",
    ".ogg",
    ".ogv",
    ".mp4",
    ".dll",
    ".exe",
    ".ipa",
    ".rs",
    ".bat",
    ".a",
    ".so",
    ".dylib",
    ".log",
)

FORBIDDEN_IPA_SUFFIXES = (
    ".dat",
    ".mg2",
    ".am2",
    ".mal",
    ".sdt",
    ".dll",
    ".exe",
    ".rs",
    ".bat",
    ".a",
    ".so",
    ".log",
)

REQUIRED_ENTITLEMENTS = (
    "get-task-allow",
    "com.apple.developer.kernel.increased-memory-limit",
    "com.apple.developer.kernel.extended-virtual-addressing",
)

FORBIDDEN_ENTITLEMENTS = (
    "platform-application",
    "com.apple.private.security.no-container",
    "com.apple.private.security.container-required",
)

LANDSCAPE_ORIENTATIONS = [
    "UIInterfaceOrientationLandscapeLeft",
    "UIInterfaceOrientationLandscapeRight",
]

CPU_TYPE_ARM64 = 0x0100000C
MH_MAGIC_64 = 0xFEEDFACF
FAT_MAGIC = 0xCAFEBABE
FAT_MAGIC_64 = 0xCAFEBABF
LC_CODE_SIGNATURE = 0x1D
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
CSMAGIC_EMBEDDED_ENTITLEMENTS = 0xFADE7171


def _kill_process_tree(pid: int) -> None:
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(pid)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    else:
        try:
            os.kill(pid, 9)
        except OSError:
            pass


def _run_with_timeout(cmd: list[str], cwd: Path | None, timeout_sec: int) -> tuple[int, str]:
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd) if cwd else None,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    try:
        out, _ = proc.communicate(timeout=timeout_sec)
        return proc.returncode, out
    except subprocess.TimeoutExpired:
        _kill_process_tree(proc.pid)
        try:
            out, _ = proc.communicate(timeout=5)
        except Exception:
            out = ""
        return 124, f"[TIMEOUT] 命令超过 {timeout_sec}s 已强杀进程树: {' '.join(cmd)}\n{out}"


def inspect_png_icon(icon_path: Path) -> dict[str, Any]:
    """纯 Python 解析 PNG IHDR，硬校验 1024x1024 且严格 24-bit 不透明 RGB（color_type == 2，无 Alpha）。"""
    if not icon_path.is_file():
        return {"ok": False, "path": str(icon_path), "error": f"图标文件不存在: {icon_path}"}
    raw = icon_path.read_bytes()
    if len(raw) < 33 or raw[:8] != b"\x89PNG\r\n\x1a\n" or raw[12:16] != b"IHDR":
        return {"ok": False, "path": str(icon_path), "error": "非合法 PNG 文件或缺少 IHDR"}
    width, height, bit_depth, color_type = struct.unpack(">IIBB", raw[16:26])
    has_trns = b"tRNS" in raw[:4096]
    errors: list[str] = []
    if (width, height) != (1024, 1024):
        errors.append(f"尺寸必须为 1024x1024，实际为 {width}x{height}")
    if bit_depth != 8 or color_type != 2 or has_trns:
        errors.append(f"必须为 24-bit 不透明 RGB（bit_depth=8, color_type=2, 无 tRNS），实际为 bit_depth={bit_depth}, color_type={color_type}, tRNS={has_trns}")
    return {
        "ok": len(errors) == 0,
        "path": str(icon_path),
        "width": width,
        "height": height,
        "bit_depth": bit_depth,
        "color_type": color_type,
        "has_trns": has_trns,
        "errors": errors,
    }


def parse_pck_entries(pck_path: Path) -> dict[str, Any]:
    """解析 Godot 4.x .pck 头部与完整文件索引表。"""
    if not pck_path.is_file():
        raise FileNotFoundError(f"PCK 文件不存在: {pck_path}")

    with pck_path.open("rb") as f:
        magic = f.read(4)
        if magic != b"GDPC":
            raise ValueError(f"非法 PCK 魔数: {magic!r} (期望 b'GDPC')")
        fmt_ver, ver_maj, ver_min, ver_patch = struct.unpack("<IIII", f.read(16))
        flags = 0
        file_base = 0
        if fmt_ver >= 2:
            flags, file_base = struct.unpack("<IQ", f.read(12))
        f.read(64)
        (file_count,) = struct.unpack("<I", f.read(4))

        entries: list[dict[str, Any]] = []
        for _ in range(file_count):
            (path_len,) = struct.unpack("<I", f.read(4))
            raw_path = f.read(path_len)
            rel = raw_path.rstrip(b"\x00").decode("utf-8", errors="replace")
            if rel.startswith("res://"):
                rel = rel[len("res://") :]
            rel = rel.lstrip("/")
            offset, size = struct.unpack("<QQ", f.read(16))
            _md5 = f.read(16)
            entry_flags = 0
            if fmt_ver >= 2:
                (entry_flags,) = struct.unpack("<I", f.read(4))
            entries.append({"path": rel, "offset": offset, "size": size, "flags": entry_flags})

    return {
        "format_version": fmt_ver,
        "engine_version": f"{ver_maj}.{ver_min}.{ver_patch}",
        "flags": flags,
        "file_base": file_base,
        "file_count": file_count,
        "file_size": pck_path.stat().st_size,
        "entries": entries,
    }


def validate_pck(pck_path: Path) -> dict[str, Any]:
    """校验 PCK 必须包含关键运行时资源，且严格 0 版权 .dat 与桌面垃圾文件泄漏。"""
    parsed = parse_pck_entries(pck_path)
    paths = [e["path"] for e in parsed["entries"]]
    lower_paths = {p.lower(): p for p in paths}

    errors: list[str] = []
    if parsed["file_count"] == 0:
        errors.append("PCK 条目数为 0")

    has_gdext = "yamitsuki.gdextension" in lower_paths
    if not has_gdext:
        errors.append("PCK 缺少 GDExtension 描述文件: yamitsuki.gdextension")

    has_main_scene = (
        "scenes/main.tscn" in lower_paths
        or "scenes/main.scn" in lower_paths
        or "scenes/main.tscn.remap" in lower_paths
    )
    if not has_main_scene:
        errors.append("PCK 缺少主场景: scenes/Main.tscn(.remap)")

    has_shader = "shaders/msk_transition.gdshader" in lower_paths
    if not has_shader:
        errors.append("PCK 缺少遮罩着色器: shaders/msk_transition.gdshader")

    has_icon_raw = "assets/icons/app_icon.png" in lower_paths
    has_icon_ctex = any(
        p.startswith(".godot/imported/app_icon.png-") and p.endswith(".ctex")
        for p in lower_paths
    )
    if not (has_icon_raw or has_icon_ctex):
        errors.append("PCK 缺少应用图标资源: assets/icons/app_icon.png 或对应 .ctex")

    has_font = any(
        p.startswith("assets/fonts/") and (p.endswith(".ttf") or p.endswith(".ttf.import"))
        for p in lower_paths
    ) or any(p.startswith(".godot/imported/") and "wenquanyi" in p for p in lower_paths)
    if not has_font:
        errors.append("PCK 缺少中文字体资产 (WenQuanYiMicroHei-CN.ttf)")

    forbidden_hits = [p for p in paths if p.lower().endswith(FORBIDDEN_PCK_SUFFIXES)]
    if forbidden_hits:
        errors.append(f"PCK 混入禁止文件 ({len(forbidden_hits)} 个): {forbidden_hits[:10]}")

    return {
        "ok": len(errors) == 0,
        "pck_path": str(pck_path),
        "file_size": parsed["file_size"],
        "engine_version": parsed["engine_version"],
        "file_count": parsed["file_count"],
        "has_gdextension": has_gdext,
        "has_main_scene": has_main_scene,
        "has_shader": has_shader,
        "has_icon_raw": has_icon_raw,
        "has_icon_ctex": has_icon_ctex,
        "has_font": has_font,
        "forbidden_hits": forbidden_hits,
        "errors": errors,
    }


def _find_godot_exe(explicit: str | None) -> Path:
    candidates = []
    if explicit:
        candidates.append(Path(explicit))
    env_godot = os.environ.get("GODOT_BIN")
    if env_godot:
        candidates.append(Path(env_godot))
    candidates.extend(
        [
            Path(r"U:\anti\yz\tools\godot\Godot_v4.3-stable_win64_console.exe"),
            Path(r"U:\anti\yz\tools\godot\Godot_v4.3-stable_win64.exe"),
        ]
    )
    which_godot = shutil.which("godot") or shutil.which("godot4")
    if which_godot:
        candidates.append(Path(which_godot))
    for cand in candidates:
        if cand.is_file():
            return cand
    raise FileNotFoundError("未找到 Godot 4.3 可执行文件，请通过 --godot 指定")


def _find_ldid(explicit: str | None) -> Path | None:
    candidates = []
    if explicit:
        candidates.append(Path(explicit))
    which_ldid = shutil.which("ldid")
    if which_ldid:
        candidates.append(Path(which_ldid))
    candidates.extend(
        [
            Path(r"U:\anti\yz\tools\ldid.exe"),
            REPO_ROOT / "tools" / "ldid.exe",
        ]
    )
    for cand in candidates:
        if cand.is_file():
            return cand
    return None


def _is_junk_relpath(rel_posix: str) -> bool:
    parts = [p for p in rel_posix.split("/") if p]
    if not parts:
        return False
    if "__MACOSX" in parts or "_CodeSignature" in parts:
        return True
    name = parts[-1]
    if name in (".DS_Store", "Thumbs.db"):
        return True
    if name.lower().endswith(".import"):
        return True
    return False


def _clean_app_bundle(app_dir: Path, remove_all_pck: bool = False) -> list[str]:
    removed: list[str] = []
    for root, dirs, files in os.walk(app_dir, topdown=True):
        root_p = Path(root)
        keep_dirs = []
        for d in dirs:
            if d in ("_CodeSignature", "__MACOSX"):
                target = root_p / d
                shutil.rmtree(target, ignore_errors=True)
                removed.append(target.relative_to(app_dir).as_posix() + "/")
            else:
                keep_dirs.append(d)
        dirs[:] = keep_dirs

        for fn in files:
            fp = root_p / fn
            rel = fp.relative_to(app_dir).as_posix()
            if _is_junk_relpath(rel) or (remove_all_pck and fn.lower().endswith(".pck")):
                fp.unlink(missing_ok=True)
                removed.append(rel)
    return removed


def _enforce_landscape_info_plist(info_path: Path) -> str:
    raw_info_bytes = info_path.read_bytes()
    info_fmt = plistlib.FMT_BINARY if raw_info_bytes.startswith(b"bplist") else plistlib.FMT_XML
    info = plistlib.loads(raw_info_bytes)
    exec_name = str(info.get("CFBundleExecutable", "")).strip()
    if not exec_name:
        raise ValueError("Info.plist 缺少 CFBundleExecutable")
    info["UISupportedInterfaceOrientations"] = list(LANDSCAPE_ORIENTATIONS)
    info["UISupportedInterfaceOrientations~ipad"] = list(LANDSCAPE_ORIENTATIONS)
    info["UIInterfaceOrientation"] = "UIInterfaceOrientationLandscapeRight"
    info["UIRequiresFullScreen"] = True
    info_path.write_bytes(plistlib.dumps(info, fmt=info_fmt))
    return exec_name


def _write_app_to_zip(app_dir: Path, out_zip: Path, main_exec_name: str | None) -> int:
    """将 .app 写入 Payload/<AppName>.app/...，强制写入 UNIX 0o755/0o644 权限位。"""
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    app_name = app_dir.name
    file_count = 0

    with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for root, dirs, files in os.walk(app_dir):
            dirs.sort()
            files.sort()
            root_p = Path(root)
            rel_dir = root_p.relative_to(app_dir).as_posix()
            arc_dir = f"Payload/{app_name}/" if rel_dir == "." else f"Payload/{app_name}/{rel_dir}/"

            dinfo = zipfile.ZipInfo(arc_dir)
            dinfo.create_system = 3
            dinfo.external_attr = (stat.S_IFDIR | 0o755) << 16
            zf.writestr(dinfo, b"")

            for fn in files:
                fp = root_p / fn
                rel_file = fp.relative_to(app_dir).as_posix()
                if _is_junk_relpath(rel_file):
                    continue
                arc_name = f"Payload/{app_name}/{rel_file}"
                zinfo = zipfile.ZipInfo.from_file(fp, arc_name)
                zinfo.create_system = 3
                zinfo.compress_type = zipfile.ZIP_DEFLATED

                is_main_exec = main_exec_name is not None and rel_file == main_exec_name
                is_dylib_or_fw_bin = (
                    fn.lower().endswith(".dylib")
                    or (".framework/" in rel_file and "." not in fn and fp.parent.name.endswith(".framework"))
                )
                if is_main_exec or is_dylib_or_fw_bin:
                    zinfo.external_attr = (0o100755 << 16)
                else:
                    zinfo.external_attr = (0o100644 << 16)

                with fp.open("rb") as src:
                    zf.writestr(zinfo, src.read(), compress_type=zipfile.ZIP_DEFLATED)
                file_count += 1
    return file_count


def _extract_app_from_shell(shell_path: Path, work_dir: Path) -> Path:
    if shell_path.is_dir() and shell_path.name.endswith(".app"):
        dst = work_dir / shell_path.name
        shutil.copytree(shell_path, dst, symlinks=True)
        return dst

    if not shell_path.is_file():
        raise FileNotFoundError(f"母包壳文件不存在: {shell_path}")

    with zipfile.ZipFile(shell_path, "r") as zf:
        zf.extractall(work_dir)

    apps = sorted(p for p in work_dir.rglob("*.app") if p.is_dir())
    if not apps:
        raise FileNotFoundError(f"在 {shell_path} 中未找到 *.app 目录")
    return apps[0]


def _inspect_macho_slice(buf: bytes, offset: int, size: int) -> dict[str, Any]:
    if offset + 32 > len(buf):
        return {"valid": False, "error": "Mach-O 头部越界"}
    magic, cputype, _cpusubtype, _filetype, ncmds, sizeofcmds, _flags, _res = struct.unpack_from(
        "<IIIIIIII", buf, offset
    )
    if magic != MH_MAGIC_64:
        return {"valid": False, "error": f"非 64-bit 小端 Mach-O (magic=0x{magic:08x})"}

    entitlements: dict[str, Any] = {}
    has_code_signature = False
    cmd_pos = offset + 32
    end_cmds = min(offset + 32 + sizeofcmds, offset + size)

    for _ in range(ncmds):
        if cmd_pos + 8 > end_cmds:
            break
        cmd, cmdsize = struct.unpack_from("<II", buf, cmd_pos)
        if cmdsize < 8:
            break
        if cmd == LC_CODE_SIGNATURE and cmdsize >= 16:
            has_code_signature = True
            dataoff, datasize = struct.unpack_from("<II", buf, cmd_pos + 8)
            sig_base = offset + dataoff
            if sig_base + 12 <= len(buf) and datasize >= 12:
                sb_magic, _sb_len, sb_count = struct.unpack_from(">III", buf, sig_base)
                if sb_magic == CSMAGIC_EMBEDDED_SIGNATURE:
                    for idx in range(sb_count):
                        idx_pos = sig_base + 12 + idx * 8
                        if idx_pos + 8 > len(buf):
                            break
                        _blob_type, blob_off = struct.unpack_from(">II", buf, idx_pos)
                        b_pos = sig_base + blob_off
                        if b_pos + 8 > len(buf):
                            continue
                        b_magic, b_len = struct.unpack_from(">II", buf, b_pos)
                        if b_magic == CSMAGIC_EMBEDDED_ENTITLEMENTS and b_len >= 8:
                            xml_bytes = buf[b_pos + 8 : b_pos + b_len]
                            try:
                                parsed_ent = plistlib.loads(xml_bytes)
                                if isinstance(parsed_ent, dict):
                                    entitlements = parsed_ent
                            except Exception as exc:
                                return {
                                    "valid": False,
                                    "cputype": cputype,
                                    "error": f"内嵌 Entitlements plist 解析失败: {exc}",
                                }
        cmd_pos += cmdsize

    return {
        "valid": True,
        "cputype": cputype,
        "is_arm64": cputype == CPU_TYPE_ARM64,
        "has_code_signature": has_code_signature,
        "entitlements": entitlements,
    }


def inspect_macho_binary(data: bytes) -> dict[str, Any]:
    """跨平台纯 Python 解析 Mach-O，硬校验为纯 arm64 单切片并提取内嵌 Entitlements。"""
    if len(data) < 32:
        return {"ok": False, "error": f"二进制过短 ({len(data)} B)"}

    (be_magic,) = struct.unpack_from(">I", data, 0)
    (le_magic,) = struct.unpack_from("<I", data, 0)

    slices: list[dict[str, Any]] = []
    if le_magic == MH_MAGIC_64:
        slices.append(_inspect_macho_slice(data, 0, len(data)))
    elif be_magic in (FAT_MAGIC, FAT_MAGIC_64):
        is_64 = be_magic == FAT_MAGIC_64
        (nfat,) = struct.unpack_from(">I", data, 4)
        pos = 8
        for _ in range(nfat):
            if is_64:
                _ct, _cs, off, sz, _al, _r = struct.unpack_from(">IIQQII", data, pos)
                pos += 32
            else:
                _ct, _cs, off, sz, _al = struct.unpack_from(">IIIII", data, pos)
                pos += 20
            slices.append(_inspect_macho_slice(data, off, sz))
    else:
        return {"ok": False, "error": f"未知 Mach-O 魔数: le=0x{le_magic:08x}, be=0x{be_magic:08x}"}

    arm64_slices = [s for s in slices if s.get("valid") and s.get("is_arm64")]
    if not arm64_slices:
        return {"ok": False, "slices": slices, "error": "未检测到 Mach-O arm64 架构切片"}
    pure_arm64 = len(slices) == 1 and len(arm64_slices) == 1

    primary = arm64_slices[0]
    return {
        "ok": True,
        "is_arm64": True,
        "pure_arm64": pure_arm64,
        "has_code_signature": bool(primary.get("has_code_signature", False)),
        "entitlements": primary.get("entitlements", {}),
        "slice_count": len(slices),
    }


def cmd_export_pck(args: argparse.Namespace) -> int:
    godot_exe = _find_godot_exe(args.godot)
    project_dir = Path(args.project).resolve()
    out_pck = Path(args.output).resolve()
    out_pck.parent.mkdir(parents=True, exist_ok=True)

    # 先硬检源图标格式（严格 1024x1024 无 Alpha RGB）
    icon_check = inspect_png_icon(project_dir / "assets" / "icons" / "app_icon.png")
    if not icon_check["ok"]:
        print(f"[FAIL] 源图标校验未通过: {icon_check}", file=sys.stderr)
        return 1

    # 导出 .pck 期间临时隔离可能存在的静态库 .a，确保 export_presets.cfg 不写 *.a 的同时 .pck 零 .a 泄漏
    ios_static_lib = project_dir / "bin" / "ios" / "libgodot_bridge.a"
    stashed_lib: Path | None = None
    stash_dir: tempfile.TemporaryDirectory[str] | None = None
    try:
        if ios_static_lib.is_file():
            stash_dir = tempfile.TemporaryDirectory(prefix="yamitsuki_stash_a_")
            stashed_lib = Path(stash_dir.name) / ios_static_lib.name
            shutil.move(str(ios_static_lib), str(stashed_lib))

        if not args.skip_import:
            rc_imp, out_imp = _run_with_timeout(
                [str(godot_exe), "--headless", "--path", str(project_dir), "--import", "--quit"],
                cwd=REPO_ROOT,
                timeout_sec=args.timeout,
            )
            if rc_imp == 124:
                print(out_imp, file=sys.stderr)
                return 124

        if out_pck.exists():
            out_pck.unlink()

        rc, out = _run_with_timeout(
            [
                str(godot_exe),
                "--headless",
                "--path",
                str(project_dir),
                "--export-pack",
                args.preset,
                str(out_pck),
            ],
            cwd=REPO_ROOT,
            timeout_sec=args.timeout,
        )
        if rc != 0 or not out_pck.is_file():
            print(f"[FAIL] Godot --export-pack 失败 (rc={rc})\n{out}", file=sys.stderr)
            return rc if rc != 0 else 1
    finally:
        if stashed_lib is not None and stashed_lib.is_file():
            ios_static_lib.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(stashed_lib), str(ios_static_lib))
        if stash_dir is not None:
            stash_dir.cleanup()

    val = validate_pck(out_pck)
    if not val["ok"]:
        print(f"[FAIL] PCK 校验未通过: {json.dumps(val, ensure_ascii=False, indent=2)}", file=sys.stderr)
        return 1

    print(
        f"[PASS] PCK 导出并校验通过: {out_pck} "
        f"(size={val['file_size']} B, files={val['file_count']}, "
        f"gdext={val['has_gdextension']}, icon={val['has_icon_raw'] or val['has_icon_ctex']}, font={val['has_font']})"
    )
    return 0


def cmd_prepare_shell(args: argparse.Namespace) -> int:
    app_src = Path(args.app).resolve()
    out_zip = Path(args.output).resolve()
    if not app_src.is_dir() or not app_src.name.endswith(".app"):
        print(f"[FAIL] --app 必须指向有效的 *.app 目录: {app_src}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="yamitsuki_shell_") as td:
        tmp_app = Path(td) / app_src.name
        shutil.copytree(app_src, tmp_app, symlinks=True)
        info_path = tmp_app / "Info.plist"
        if not info_path.is_file():
            print(f"[FAIL] .app 缺少 Info.plist: {info_path}", file=sys.stderr)
            return 1
        exec_name = _enforce_landscape_info_plist(info_path)
        print("[INFO] 已锁定 Info.plist 为双向横屏 (LandscapeLeft / LandscapeRight) 且 UIRequiresFullScreen=true")

        _clean_app_bundle(tmp_app, remove_all_pck=args.strip_pck)
        count = _write_app_to_zip(tmp_app, out_zip, exec_name)

    print(f"[PASS] Shell.zip 已生成: {out_zip} (files={count}, exec={exec_name})")
    return 0


def cmd_package(args: argparse.Namespace) -> int:
    shell_path = Path(args.app_shell).resolve()
    pck_path = Path(args.pck).resolve()
    out_ipa = Path(args.output).resolve()

    ent_path = Path(args.entitlements).resolve() if args.entitlements else (REPO_ROOT / "Entitlements_TrollStore.plist")
    ldid_exe = _find_ldid(args.ldid)

    pck_check = validate_pck(pck_path)
    if not pck_check["ok"]:
        print(f"[FAIL] 输入 PCK 校验未通过: {pck_check['errors']}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="yamitsuki_pkg_") as td:
        app_dir = _extract_app_from_shell(shell_path, Path(td))
        info_path = app_dir / "Info.plist"
        if not info_path.is_file():
            print(f"[FAIL] 母包缺少 Info.plist: {info_path}", file=sys.stderr)
            return 1

        exec_name = _enforce_landscape_info_plist(info_path)
        print("[INFO] 已锁定 Info.plist 为双向横屏 (LandscapeLeft / LandscapeRight) 且 UIRequiresFullScreen=true")

        exec_path = app_dir / exec_name
        if not exec_path.is_file():
            print(f"[FAIL] 主可执行文件不存在: {exec_path}", file=sys.stderr)
            return 1

        _clean_app_bundle(app_dir, remove_all_pck=True)

        target_pck_name = f"{exec_name}.pck"
        shutil.copy2(pck_path, app_dir / target_pck_name)

        # 同步反写工作区母包目录（防母包回退旧版）
        if args.sync_app_dir:
            sync_dir = Path(args.sync_app_dir).resolve()
            if sync_dir.is_dir():
                for old_pck in sync_dir.glob("*.pck"):
                    if old_pck.name != target_pck_name:
                        old_pck.unlink(missing_ok=True)
                shutil.copy2(pck_path, sync_dir / target_pck_name)
                print(f"[INFO] 已同步反写最新 PCK 至工作区母包: {sync_dir / target_pck_name}")

        if not args.skip_sign:
            if ldid_exe is not None and ent_path.is_file():
                rc, out = _run_with_timeout(
                    [str(ldid_exe), f"-S{ent_path}", str(exec_path)],
                    cwd=REPO_ROOT,
                    timeout_sec=30,
                )
                if rc != 0:
                    print(f"[FAIL] ldid 签名失败 (rc={rc}): {out}", file=sys.stderr)
                    return rc
                print(f"[INFO] 已通过 ldid 注入权限: {ent_path.name} -> {exec_name}")
            else:
                print(
                    f"[WARN] 跳过 ldid 重签 (ldid={ldid_exe}, entitlements_exists={ent_path.is_file()})，沿用母包现有签名"
                )

        file_count = _write_app_to_zip(app_dir, out_ipa, exec_name)

    print(
        f"[PASS] TrollStore .ipa 打包完成: {out_ipa} "
        f"(size={out_ipa.stat().st_size} B, files={file_count}, exec={exec_name}, pck={target_pck_name})"
    )
    return 0


def cmd_verify_ipa(args: argparse.Namespace) -> int:
    ipa_path = Path(args.ipa).resolve()
    report_path = Path(args.report).resolve() if args.report else (REPO_ROOT / "reports" / "ipa_report.json")
    icon_path = Path(args.icon).resolve() if args.icon else (REPO_ROOT / "godot_app" / "assets" / "icons" / "app_icon.png")
    report_path.parent.mkdir(parents=True, exist_ok=True)

    errors: list[str] = []
    icon_check = inspect_png_icon(icon_path)
    if not icon_check["ok"]:
        errors.append(f"源图标校验失败: {icon_check.get('errors') or icon_check.get('error')}")

    report: dict[str, Any] = {
        "passed": False,
        "ipa_path": str(ipa_path),
        "ipa_size": ipa_path.stat().st_size if ipa_path.is_file() else 0,
        "app_name": "",
        "bundle_identifier": "",
        "executable_name": "",
        "executable_unix_mode": "",
        "icon_check": icon_check,
        "macho": {},
        "info_plist_checks": {},
        "entitlements": {},
        "pck_validation": {},
        "junk_files": [],
        "forbidden_ipa_files": [],
        "errors": errors,
    }

    if not ipa_path.is_file():
        errors.append(f"IPA 文件不存在: {ipa_path}")
        report_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"[FAIL] {errors[-1]}", file=sys.stderr)
        return 1

    with zipfile.ZipFile(ipa_path, "r") as zf:
        infos = zf.infolist()
        names = [zi.filename for zi in infos]

        app_names = sorted(
            {
                n.split("/")[1]
                for n in names
                if n.startswith("Payload/") and len(n.split("/")) >= 3 and n.split("/")[1].endswith(".app")
            }
        )
        if len(app_names) != 1:
            errors.append(f"Payload/ 下必须存在唯一 *.app，实际找到: {app_names}")
            report_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
            print(f"[FAIL] {errors[-1]}", file=sys.stderr)
            return 1

        app_name = app_names[0]
        app_prefix = f"Payload/{app_name}/"
        report["app_name"] = app_name

        junk_hits: list[str] = []
        forbidden_ipa_hits: list[str] = []
        for n in names:
            if n.startswith("__MACOSX/") or "/__MACOSX/" in n:
                junk_hits.append(n)
                continue
            if n.startswith(app_prefix):
                rel = n[len(app_prefix) :]
                if _is_junk_relpath(rel):
                    junk_hits.append(n)
                if not n.endswith("/") and rel.lower().endswith(FORBIDDEN_IPA_SUFFIXES):
                    forbidden_ipa_hits.append(n)
        report["junk_files"] = junk_hits
        report["forbidden_ipa_files"] = forbidden_ipa_hits
        if junk_hits:
            errors.append(f"IPA 包含禁止残留文件 ({len(junk_hits)} 项): {junk_hits[:10]}")
        if forbidden_ipa_hits:
            errors.append(f"IPA 泄漏禁止资产/构建文件 ({len(forbidden_ipa_hits)} 项): {forbidden_ipa_hits[:10]}")

        info_entry = app_prefix + "Info.plist"
        if info_entry not in names:
            errors.append(f"缺少 {info_entry}")
            exec_name = ""
        else:
            raw_info = zf.read(info_entry)
            info = plistlib.loads(raw_info)
            exec_name = str(info.get("CFBundleExecutable", "")).strip()
            report["bundle_identifier"] = str(info.get("CFBundleIdentifier", ""))
            report["executable_name"] = exec_name
            plist_checks = {
                "UIFileSharingEnabled": info.get("UIFileSharingEnabled"),
                "LSSupportsOpeningDocumentsInPlace": info.get("LSSupportsOpeningDocumentsInPlace"),
                "ITSAppUsesNonExemptEncryption": info.get("ITSAppUsesNonExemptEncryption"),
                "UIRequiresFullScreen": info.get("UIRequiresFullScreen"),
                "MinimumOSVersion": info.get("MinimumOSVersion"),
                "UIInterfaceOrientation": info.get("UIInterfaceOrientation"),
                "UISupportedInterfaceOrientations": info.get("UISupportedInterfaceOrientations"),
                "UISupportedInterfaceOrientations~ipad": info.get("UISupportedInterfaceOrientations~ipad"),
            }
            report["info_plist_checks"] = plist_checks
            if raw_info.lstrip().startswith(b"<?xml") or b"<plist" in raw_info[:256]:
                xml_txt = raw_info.decode("utf-8", errors="replace")
                for dup_key in (
                    "UIFileSharingEnabled",
                    "LSSupportsOpeningDocumentsInPlace",
                    "ITSAppUsesNonExemptEncryption",
                ):
                    cnt = xml_txt.count(f"<key>{dup_key}</key>")
                    if cnt > 1:
                        errors.append(f"Info.plist 中 {dup_key} 键重复出现 {cnt} 次")
            if not exec_name:
                errors.append("Info.plist 缺少 CFBundleExecutable")
            if plist_checks["UIFileSharingEnabled"] is not True:
                errors.append("Info.plist 缺少 UIFileSharingEnabled=true")
            if plist_checks["LSSupportsOpeningDocumentsInPlace"] is not True:
                errors.append("Info.plist 缺少 LSSupportsOpeningDocumentsInPlace=true")
            if plist_checks["ITSAppUsesNonExemptEncryption"] is not False:
                errors.append("Info.plist 缺少 ITSAppUsesNonExemptEncryption=false")
            if plist_checks["UIRequiresFullScreen"] is not True:
                errors.append("Info.plist 缺少 UIRequiresFullScreen=true")
            for orient_key in ("UISupportedInterfaceOrientations", "UISupportedInterfaceOrientations~ipad"):
                orients = info.get(orient_key)
                if not isinstance(orients, list) or not orients:
                    errors.append(f"Info.plist 缺少 {orient_key}")
                else:
                    if any("Portrait" in str(o) for o in orients):
                        errors.append(f"Info.plist {orient_key} 禁止包含竖屏方向: {orients}")
                    if not all(o in orients for o in LANDSCAPE_ORIENTATIONS):
                        errors.append(f"Info.plist {orient_key} 缺少双向横屏配置: {orients}")

        if exec_name:
            exec_entry = app_prefix + exec_name
            exec_info = next((zi for zi in infos if zi.filename == exec_entry), None)
            if exec_info is None:
                errors.append(f"缺少主可执行文件: {exec_entry}")
            else:
                unix_mode = (exec_info.external_attr >> 16) & 0o777
                report["executable_unix_mode"] = oct(unix_mode)
                if unix_mode != 0o755:
                    errors.append(f"主可执行文件 UNIX 权限必须为 0o755，当前为 {oct(unix_mode)}")

                macho_info = inspect_macho_binary(zf.read(exec_entry))
                report["macho"] = {
                    "ok": macho_info.get("ok", False),
                    "is_arm64": macho_info.get("is_arm64", False),
                    "pure_arm64": macho_info.get("pure_arm64", False),
                    "has_code_signature": macho_info.get("has_code_signature", False),
                    "slice_count": macho_info.get("slice_count", 0),
                    "error": macho_info.get("error", ""),
                }
                if not macho_info.get("ok", False):
                    errors.append(f"Mach-O 校验失败: {macho_info.get('error', 'unknown')}")
                else:
                    if not macho_info.get("pure_arm64", False):
                        errors.append(f"二进制必须为纯 arm64 单切片，当前 slice_count={macho_info.get('slice_count')}")
                    ents = macho_info.get("entitlements", {})
                    report["entitlements"] = ents
                    for req in REQUIRED_ENTITLEMENTS:
                        if ents.get(req) is not True:
                            errors.append(f"二进制缺少必需 TrollStore 权限: {req}=true")
                    for bad in FORBIDDEN_ENTITLEMENTS:
                        if bad in ents:
                            errors.append(f"二进制包含禁用私有权限: {bad}")

            pck_entry = app_prefix + f"{exec_name}.pck"
            extra_pcks = [
                n
                for n in names
                if n.startswith(app_prefix) and n.lower().endswith(".pck") and n != pck_entry
            ]
            if extra_pcks:
                errors.append(f"IPA 包含多余的异名 PCK 文件: {extra_pcks}")
            if pck_entry not in names:
                errors.append(f"缺少与主可执行文件同名的 PCK: {pck_entry}")
            else:
                with tempfile.TemporaryDirectory(prefix="yamitsuki_verify_pck_") as td:
                    tmp_pck = Path(td) / f"{exec_name}.pck"
                    tmp_pck.write_bytes(zf.read(pck_entry))
                    pck_val = validate_pck(tmp_pck)
                    report["pck_validation"] = pck_val
                    if not pck_val["ok"]:
                        errors.extend(pck_val["errors"])

    report["passed"] = len(errors) == 0
    report_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

    if not report["passed"]:
        print(f"[FAIL] IPA 验真未通过 ({len(errors)} 项错误)，详情见 {report_path}:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"[PASS] IPA 验真全绿: {ipa_path} "
        f"(pure_arm64={report['macho'].get('pure_arm64')}, mode={report['executable_unix_mode']}, "
        f"icon_rgb={report['icon_check'].get('ok')}, "
        f"entitlements={sorted(report['entitlements'].keys())}, "
        f"pck_files={report['pck_validation'].get('file_count', 0)}, report={report_path})"
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="《病みつきヤンデレハーレム！》TrollStore iOS 打包与验真工具")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_exp = sub.add_parser("export-pck", help="导出并校验 Godot .pck")
    p_exp.add_argument("--godot", default=None, help="Godot 4.3 可执行文件路径")
    p_exp.add_argument("--project", default=str(REPO_ROOT / "godot_app"), help="Godot 工程目录")
    p_exp.add_argument("--preset", default="iOS", help="导出预设名（默认 iOS）")
    p_exp.add_argument("--output", default=str(REPO_ROOT / "build" / "ios" / "YamitsukiYandere_iOS.pck"), help="输出 .pck 路径")
    p_exp.add_argument("--timeout", type=int, default=90, help="单步硬超时秒数")
    p_exp.add_argument("--skip-import", action="store_true", help="跳过前置 --import")

    p_sh = sub.add_parser("prepare-shell", help="将 .app 打包为干净的 Shell.zip")
    p_sh.add_argument("--app", required=True, help="xcodebuild 产出的 *.app 目录")
    p_sh.add_argument("--output", required=True, help="输出 Shell.zip 路径")
    p_sh.add_argument("--strip-pck", action="store_true", help="剥离壳内旧 .pck")

    p_pkg = sub.add_parser("package", help="注入最新 .pck 并生成 TrollStore .ipa")
    p_pkg.add_argument("--app-shell", required=True, help="Shell.zip 或 *.app 目录")
    p_pkg.add_argument("--pck", required=True, help="最新导出的 .pck 路径")
    p_pkg.add_argument("--output", required=True, help="输出 .ipa 路径")
    p_pkg.add_argument("--entitlements", default=None, help="Entitlements_TrollStore.plist 路径")
    p_pkg.add_argument("--ldid", default=None, help="ldid 可执行文件路径")
    p_pkg.add_argument("--skip-sign", action="store_true", help="跳过 ldid 签名（适用于 macOS 已预签场景）")
    p_pkg.add_argument("--sync-app-dir", default=None, help="同步反写最新 PCK 的工作区母包 .app 目录")

    p_ver = sub.add_parser("verify-ipa", help="跨平台硬校验 .ipa 并落盘 ipa_report.json")
    p_ver.add_argument("--ipa", required=True, help="待验真的 .ipa 路径")
    p_ver.add_argument("--icon", default=None, help="源 1024x1024 无 Alpha RGB app_icon.png 路径")
    p_ver.add_argument("--report", default=str(REPO_ROOT / "reports" / "ipa_report.json"), help="验真报告输出路径")

    ns = parser.parse_args()
    if ns.cmd == "export-pck":
        return cmd_export_pck(ns)
    if ns.cmd == "prepare-shell":
        return cmd_prepare_shell(ns)
    if ns.cmd == "package":
        return cmd_package(ns)
    return cmd_verify_ipa(ns)


if __name__ == "__main__":
    sys.exit(main())
