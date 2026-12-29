"""Generate THIRD_PARTY_LICENSES.txt from cargo metadata and vendored C libraries."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "THIRD_PARTY_LICENSES.txt"

# Runtime dependencies actually linked into the target binary (excluding build/dev-only crates).
LICENSE_CANDIDATES = (
    "LICENSE",
    "LICENSE.txt",
    "LICENSE.md",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "COPYING",
    "COPYRIGHT",
)


def collect_runtime_packages() -> list[dict]:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=ROOT,
        text=True,
        encoding="utf-8",
    )
    meta = json.loads(raw)
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root_id = meta["resolve"]["root"]

    visited: set[str] = set()
    stack = [root_id]
    while stack:
        cur = stack.pop()
        if cur in visited:
            continue
        visited.add(cur)
        for dep in nodes[cur]["deps"]:
            kinds = {dk.get("kind") for dk in dep.get("dep_kinds", [])}
            # Include normal runtime deps (kind is None), skip dev-only and build-only deps.
            if None in kinds:
                stack.append(dep["pkg"])

    runtime = [pkgs[pid] for pid in visited if pid != root_id]
    runtime.sort(key=lambda p: (p["name"].lower(), p["version"]))
    return runtime


def find_license_text(pkg_dir: Path) -> str | None:
    for name in LICENSE_CANDIDATES:
        p = pkg_dir / name
        if p.is_file():
            return p.read_text(encoding="utf-8", errors="replace").strip()
    return None


def main() -> None:
    runtime = collect_runtime_packages()

    lines: list[str] = []
    lines.append("VRChatScreenshotCompressor - サードパーティライセンス情報")
    lines.append("=" * 60)
    lines.append("")
    lines.append("本ソフトウェアは以下のオープンソースソフトウェアを同梱・静的リンクしています。")
    lines.append("")
    lines.append("=" * 60)
    lines.append("同梱・静的リンクしているサードパーティライブラリ一覧")
    lines.append("=" * 60)
    lines.append("")

    for p in runtime:
        lic = p.get("license") or "Unknown"
        repo = p.get("repository") or p.get("homepage") or ""
        suffix = f"  ({repo})" if repo else ""
        lines.append(f"- {p['name']} {p['version']} : {lic}{suffix}")

    lines.append("")
    lines.append("=" * 60)
    lines.append("主な同梱ネイティブ C/C++ ライブラリのライセンス本文")
    lines.append("=" * 60)
    lines.append("")

    # Extract vendored C/C++ library licenses from jxl-codec-sys and libwebp-sys
    by_name = {p["name"]: Path(p["manifest_path"]).parent for p in runtime}
    native_entries: list[tuple[str, Path]] = []
    if "libwebp-sys" in by_name:
        d = by_name["libwebp-sys"]
        for cand in (d / "vendor" / "COPYING", d / "COPYING"):
            if cand.is_file():
                native_entries.append(("libwebp (BSD-3-Clause)", cand))
                break
    if "jxl-codec-sys" in by_name:
        d = by_name["jxl-codec-sys"]
        for label, rel in (
            ("libjxl (BSD-3-Clause)", Path("libjxl/LICENSE")),
            ("brotli (MIT)", Path("libjxl/third_party/brotli/LICENSE")),
            ("highway (Apache-2.0 / BSD-3-Clause)", Path("libjxl/third_party/highway/LICENSE")),
            ("skcms (BSD-3-Clause)", Path("libjxl/third_party/skcms/LICENSE")),
        ):
            cand = d / rel
            if cand.is_file():
                native_entries.append((label, cand))

    for label, path in native_entries:
        lines.append(f"--- {label} ---")
        lines.append(path.read_text(encoding="utf-8", errors="replace").strip())
        lines.append("")

    lines.append("=" * 60)
    lines.append("直接依存クレートのライセンス本文")
    lines.append("=" * 60)
    lines.append("")

    direct_names = {
        "chrono",
        "crc32fast",
        "flate2",
        "jxl-codec",
        "jxl-codec-sys",
        "libwebp-sys",
        "png",
        "rayon",
        "serde",
        "serde_json",
        "sha2",
        "thiserror",
        "walkdir",
        "windows-sys",
    }
    for p in runtime:
        if p["name"] not in direct_names:
            continue
        pkg_dir = Path(p["manifest_path"]).parent
        text = find_license_text(pkg_dir)
        lines.append(f"--- {p['name']} {p['version']} ({p.get('license')}) ---")
        if text:
            lines.append(text)
        else:
            lines.append(f"License: {p.get('license')}")
        lines.append("")

    OUT.write_text("\n".join(lines).rstrip() + "\n", encoding="utf-8")
    print(f"Wrote {OUT} ({OUT.stat().st_size} bytes, {len(runtime)} runtime crates, {len(native_entries)} native libs)")


if __name__ == "__main__":
    main()
