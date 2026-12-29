#!/usr/bin/env python3
"""打包 8 个 zip 插件（Rust cdylib + plugin.json）。

用法:
  python tools/package_plugins.py            # cargo build --release + 打包 → dist/plugins/
  python tools/package_plugins.py --deploy   # 打包后拷到 TEST 部署位 plugins/（重启守护生效）

路径可用命令行参数或环境变量覆盖（默认保持仓库相对路径）：
  --root DIR / WBOX_ROOT                 项目目录
  --cargo FILE / WBOX_CARGO              cargo.exe 路径
  --mingw-bin DIR / WBOX_MINGW_BIN       MinGW bin 目录（提供 dlltool/as/gcc/windres）
  --gcc FILE / WBOX_MINGW_GCC            显式 MinGW gcc 链接器（缺省先查 PATH，再回退常见安装位）
  --release-dir DIR / WBOX_RELEASE_DIR   产物 DLL 所在目录（默认 target/release 或 CARGO_TARGET_DIR/release）
  --dist-dir DIR / WBOX_DIST_DIR         打包输出目录（默认 <root>/dist/plugins）
  --deploy-dir DIR / WBOX_DEPLOY_DIR     --deploy 目标插件目录（默认 <root>/plugins）
  --key FILE / WBOX_MINISIGN_KEY         minisign 私钥路径（默认 <root>/tools/minisign.key）
  --skip-build                           跳过 cargo build，直接打包既有产物
  --help                                 查看帮助

包结构对齐生产 wbox-plugins: plugin.json {id,version,entry} + 入口 DLL。
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"
DIST = ROOT / "dist" / "plugins"
DEPLOY_DIR = ROOT / "plugins"
CARGO = Path.home() / ".cargo" / "bin" / "cargo.exe"
# windows-gnu 工具链的 dlltool 需要 as.exe（rustup 不带），w64devkit 提供；
# 两个目录都要在 PATH，且不能带 w64devkit 的 gcc（干扰 rustc 自带链接器）
MINGW_BIN = ROOT / "tools" / "mingw-bin"
GCC_OVERRIDE = None
RELEASE_DIR_OVERRIDE = None
KEYFILE = ROOT / "tools" / "minisign.key"


def configure(args: argparse.Namespace) -> None:
    global ROOT, CRATES, DIST, DEPLOY_DIR, CARGO, MINGW_BIN, GCC_OVERRIDE, RELEASE_DIR_OVERRIDE, KEYFILE
    if args.root:
        ROOT = Path(args.root).resolve()
    CRATES = ROOT / "crates"
    DIST = Path(args.dist_dir).resolve() if args.dist_dir else ROOT / "dist" / "plugins"
    DEPLOY_DIR = Path(args.deploy_dir).resolve() if args.deploy_dir else ROOT / "plugins"
    CARGO = Path(args.cargo) if args.cargo else (Path.home() / ".cargo" / "bin" / "cargo.exe")
    MINGW_BIN = Path(args.mingw_bin) if args.mingw_bin else ROOT / "tools" / "mingw-bin"
    GCC_OVERRIDE = Path(args.gcc) if args.gcc else (
        Path(os.environ["WBOX_MINGW_GCC"]) if os.environ.get("WBOX_MINGW_GCC") else None
    )
    RELEASE_DIR_OVERRIDE = Path(args.release_dir) if args.release_dir else (
        Path(os.environ["WBOX_RELEASE_DIR"]) if os.environ.get("WBOX_RELEASE_DIR") else None
    )
    KEYFILE = Path(args.key).resolve() if args.key else ROOT / "tools" / "minisign.key"


def target_release_dir() -> Path:
    if RELEASE_DIR_OVERRIDE is not None:
        return RELEASE_DIR_OVERRIDE
    tdir = os.environ.get("CARGO_TARGET_DIR")
    return (Path(tdir) if tdir else (ROOT / "target")) / "release"


def resolve_gcc() -> Path:
    if GCC_OVERRIDE is not None:
        if not GCC_OVERRIDE.exists():
            raise SystemExit(f"指定 mingw gcc 不存在: {GCC_OVERRIDE}")
        return GCC_OVERRIDE
    candidates = []
    for name in ("x86_64-w64-mingw32-gcc.exe", "x86_64-w64-mingw32-gcc"):
        found = shutil.which(name)
        if found:
            candidates.append(Path(found))
            break
    candidates.extend([
        MINGW_BIN / "x86_64-w64-mingw32-gcc.exe",
        Path("C:/Tools/mingw64/bin/x86_64-w64-mingw32-gcc.exe"),
    ])
    gcc = next((p for p in candidates if p.exists()), None)
    if gcc is None:
        raise SystemExit(
            "缺 mingw gcc 链接器，候选都不存在: "
            + ", ".join(str(p) for p in candidates)
            + "（用 --gcc 或 WBOX_MINGW_GCC 指定，或把 x86_64-w64-mingw32-gcc.exe 加入 PATH）"
        )
    return gcc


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
    gcc = resolve_gcc()
    env["RUSTFLAGS"] = f"-C linker={gcc.as_posix()}"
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

    keyfile = KEYFILE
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
    dest = DEPLOY_DIR
    dest.mkdir(parents=True, exist_ok=True)
    for z in zips:
        pid = z.name.rsplit("-", 1)[0]
        for old in dest.glob(f"{pid}-*.zip"):
            if old.name != z.name:
                old.unlink(missing_ok=True)
        shutil.copy2(z, dest / z.name)
    print(f"== 已拷 {len(zips)} 个包到 {dest}（重启守护生效）==")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="打包 8 个 ABI v3 Rust zip 插件（含 minisign 签名）")
    p.add_argument("--root", default=os.environ.get("WBOX_ROOT"), help="项目目录（默认脚本上级目录）")
    p.add_argument("--cargo", default=os.environ.get("WBOX_CARGO"), help="cargo.exe 路径")
    p.add_argument("--mingw-bin", default=os.environ.get("WBOX_MINGW_BIN"), help="MinGW bin 目录")
    p.add_argument("--gcc", default=None, help="MinGW gcc 链接器（默认按环境/候选查找）")
    p.add_argument("--release-dir", default=None, help="release 产物目录（默认 target/release）")
    p.add_argument("--dist-dir", default=os.environ.get("WBOX_DIST_DIR"), help="zip 输出目录")
    p.add_argument("--deploy-dir", default=os.environ.get("WBOX_DEPLOY_DIR"), help="--deploy 目标目录")
    p.add_argument("--key", default=os.environ.get("WBOX_MINISIGN_KEY"), help="minisign 私钥路径（默认 <root>/tools/minisign.key）")
    p.add_argument("--deploy", action="store_true", help="打包后拷贝到部署位 plugins/")
    p.add_argument("--skip-build", action="store_true", help="跳过 cargo build，仅打包")
    return p.parse_args(argv)


if __name__ == "__main__":
    args = parse_args()
    configure(args)
    if not args.skip_build:
        build()
    zips = package()
    if args.deploy:
        deploy(zips)
