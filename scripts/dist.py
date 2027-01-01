#!/usr/bin/env python3
"""原生构建 Synly 安装包或独立的中转服务归档."""

import argparse
import json
import os
from pathlib import Path
import shutil

import release_common as rc


def package_version_fallback():
    metadata = rc.run(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"])
    packages = {p["name"]: p["version"] for p in json.loads(metadata)["packages"]}
    if packages["synly"] != packages["synly-relay"]:
        rc.die("桌面端和中转服务的包版本不一致")
    return packages["synly"]


def package_desktop(binary, version, platform, arch, target, fake):
    output_dir = os.environ.get("DIST_DIR", "dist")
    if platform == "windows":
        command = [shutil.which("pwsh") or "powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
                   rc.script_path("package-windows.ps1"), "-Binary", str(binary),
                   "-OutputDir", output_dir, "-Version", version, "-Arch", arch]
        if fake:
            command.append("-Fake")
    else:
        os.environ["SYNLY_PACKAGE_BINARY"] = str(binary)
        command = ["bash", rc.script_path(f"package-{platform}.sh"), version, target, output_dir]
    rc.run(command, capture=False)


def main():
    rc.configure_output_encoding()
    rc.repo_root()
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--relay", action="store_true", help="只构建中转服务")
    mode.add_argument("--fake", action="store_true", help="构建自动更新测试安装包")
    mode.add_argument("--version-only", action="store_true", help="只输出构建版本")
    args = parser.parse_args()

    if args.fake:
        os.environ["SYNLY_BUILD_VERSION"] = "v0.0.0"
        os.environ["SYNLY_FAKE_DIST"] = "1"
    display, version = rc.resolve_versions(rc.script_path("build-version.py"), package_version_fallback)
    if args.version_only:
        print(display)
        return

    platform, arch = rc.target_platform(), rc.target_arch()
    host = next(line.split()[1] for line in rc.run(["rustc", "-vV"]).splitlines() if line.startswith("host: "))
    target = os.environ.get("RUST_TARGET", host)
    if target != host:
        rc.die(f"需要原生构建: 当前工具链为 {host}, 预期 {target}")

    name = "synly-relay" if args.relay else "synly"
    print(f"构建 {name} {display} ({target})", flush=True)
    os.environ["SYNLY_BUILD_VERSION"] = display
    command = ["cargo", "build", "--release", "--locked", "-p", name, "--bin", name]
    output = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    if not args.relay:
        # 与现有安装脚本使用相同的显式 target, 避免打入上次构建的文件.
        os.environ["SYNLY_DISTRIBUTION_FORM"] = "installer"
        os.environ["SYNLY_BUNDLE_SDL"] = "1" if platform == "linux" else "0"
        command.extend(["--target", target, "--features", "sdl2-audio"])
        output /= target
    rc.run(command, capture=False)

    binary = output / "release" / (name + (".exe" if platform == "windows" else ""))
    if not os.access(binary, os.X_OK):
        rc.die(f"缺少可执行文件: {binary}")
    rc.check_binary_format(binary, platform)
    rc.check_binary_arch(binary, platform, arch)
    if args.relay:
        rc.smoke_check([str(binary)], ["--version"], display)
        rc.archive(str(binary.parent), [binary.name], name, version, target=(platform, arch),
                   dist_dir=os.environ.get("DIST_DIR", "dist"))
    else:
        rc.check_version_string(binary, display)
        package_desktop(binary, version, platform, arch, target, args.fake)


if __name__ == "__main__":
    main()
