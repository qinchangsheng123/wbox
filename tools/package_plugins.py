#!/usr/bin/env python3
"""打包 8 个 zip 插件（Rust cdylib + plugin.json）。

用法:
  python tools/package_plugins.py            # cargo build --release + 打包 → dist/plugins/
  python tools/package_plugins.py --deploy   # 打包后拷到 TEST 部署位 plugins/（重启守护生效）

包结构对齐生产 wbox-plugins: plugin.json {id,version,entry} + 入口 DLL。
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"
DIST = ROOT / "dist" / "plugins"
CARGO = Path.home() / ".cargo" / "bin" / "cargo.exe"
# windows-gnu 工具链的 dlltool 需要 as.exe（rustup 不带），w64devkit 提供；
# 两个目录都要在 PATH，且不能带 w64devkit 的 gcc（干扰 rustc 自带链接器）
MINGW_BIN = ROOT / "tools" / "mingw-bin"


def target_release_dir() -> Path:
    tdir = os.environ.get("CARGO_TARGET_DIR")
    return (Path(tdir) if tdir else (ROOT / "target")) / "release"


def build() -> None:
    # P3/C38：逐个插件包独立执行 cargo build --release --offline -p <crate>，
    # 避免 --workspace 触发特征合并把主程序的 wmi/sysinfo/winreg 拉进轻量插件 DLL。
    print("== cargo build --release --offline（按插件独立裁剪构建）==")
    env = dict(os.environ)
    tool_bins = [
        str(MINGW_BIN),
        str(Path.home() / ".rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained"),
    ]
    env["PATH"] = os.pathsep.join(tool_bins) + os.pathsep + env.get("PATH", "")
    # v0.9.0 起 workspace cdylib 会走 dlltool；rustup self-contained 的 gcc-shim
    # 找不到 mingw crt，必须显式用真 mingw gcc 当链接驱动。
    # 2026-12-23：C:\Tools 已不存在（12-16 盘符整理），按候选顺序取第一个存在的 gcc。
    gcc_candidates = [
        "C:/Tools/mingw64/bin/x86_64-w64-mingw32-gcc.exe",
        "D:/01-Tools/mingw64/bin/x86_64-w64-mingw32-gcc.exe",
    ]
    gcc = next((p for p in gcc_candidates if Path(p).exists()), None)
    if gcc is None:
        raise SystemExit(f"缺 mingw gcc 链接器，候选都不存在: {gcc_candidates}")
    env["RUSTFLAGS"] = f"-C linker={gcc}"
    for crate_dir in sorted(CRATES.iterdir()):
        if not (crate_dir / "plugin.json").exists():
            continue
        pkg = crate_dir.name
        print(f"  building {pkg} ...")
        subprocess.run(
            [str(CARGO), "build", "--release", "--offline", "-p", pkg],
            cwd=ROOT,
            check=True,
            env=env,
        )


def package() -> list[Path]:
    # v0.9.1: 对入口 DLL 做 minisign 签名，签名文本写进包内 plugin.json.signature。
    # 私钥只留在本地 tools/minisign.key（gitignore 排除）；公钥固化在内核里验签。
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import minisign_sign

    keyfile = ROOT / "tools" / "minisign.key"
    if not keyfile.exists():
        raise SystemExit(f"缺签名私钥: {keyfile}（python tools/minisign_sign.py keygen <path>）")
    DIST.mkdir(parents=True, exist_ok=True)
    rel_dir = target_release_dir()
    out = []
    for crate_dir in sorted(CRATES.iterdir()):
        manifest = crate_dir / "plugin.json"
        if not manifest.exists():
            continue
        doc = json.loads(manifest.read_text(encoding="utf-8"))
        pid, ver = doc["id"], doc["version"]
        dll = rel_dir / doc["entry"]
        if not dll.exists():
            raise SystemExit(f"缺 DLL: {dll}（先 build）")
        doc["signature"] = minisign_sign.sign_bytes(dll.read_bytes(), keyfile, f"{pid}-{ver}")
        manifest_bytes = json.dumps(doc, ensure_ascii=False, indent=2).encode("utf-8")
        for old in DIST.glob(f"{pid}-*.zip"):
            old.unlink(missing_ok=True)
        zpath = DIST / f"{pid}-{ver}.zip"
        with __import__("zipfile").ZipFile(
            zpath, "w", __import__("zipfile").ZIP_DEFLATED, compresslevel=9
        ) as z:
            z.writestr("plugin.json", manifest_bytes)
            z.write(dll, doc["entry"])
        out.append(zpath)
        print(f"  {zpath.name}  ({zpath.stat().st_size:,} B)")
    return out


def deploy(zips: list[Path]) -> None:
    dest = ROOT / "plugins"
    dest.mkdir(exist_ok=True)
    for z in zips:
        pid = z.name.rsplit("-", 1)[0]
        for old in dest.glob(f"{pid}-*.zip"):
            if old.name != z.name:
                old.unlink(missing_ok=True)
        shutil.copy2(z, dest / z.name)
    print(f"== 已拷 {len(zips)} 个包到 {dest}（重启守护生效）==")


if __name__ == "__main__":
    build()
    zips = package()
    if "--deploy" in sys.argv:
        deploy(zips)
