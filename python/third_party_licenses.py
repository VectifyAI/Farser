"""Writes LICENSE-THIRD-PARTY: the licenses of the code, fonts and data that are built into the wheel.

build-wheel.sh runs it. It needs cargo and nothing else.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).parent
TARGETS = [
    f"{cpu}-{system}"
    for cpu in ("x86_64", "aarch64")
    for system in ("apple-darwin", "unknown-linux-gnu", "pc-windows-msvc")
]
LICENSE_FILE = re.compile(r"licen[cs]e|copying|notice|copyright", re.IGNORECASE)
NOT_LICENSES = (".rs", ".py", ".yml", ".toml")
NOT_BUILT_IN = {".github", "target", "tests", "wasm"}
HEADER = """\
Farser is under the MIT License, in the file LICENSE. Built into it is what follows,
each part under its own license. What can be used under the MIT License or another one is used
under the MIT License.

The CMaps in external/bcmaps, for text in Chinese, Japanese and Korean fonts: Adobe's, under the
license that follows.

"""


def dependencies() -> list[dict]:
    """The packages that are linked into the wheel on any target, without Farser's own."""
    found = {}
    for target in TARGETS:
        command = ["cargo", "metadata", "--locked", "--format-version=1", f"--filter-platform={target}"]
        data = json.loads(subprocess.check_output(command, cwd=HERE))
        packages = {p["id"]: p for p in data["packages"]}
        nodes = {n["id"]: n for n in data["resolve"]["nodes"]}
        waiting, seen = [data["resolve"]["root"]], set()
        while waiting:
            package = waiting.pop()
            if package not in seen:
                seen.add(package)
                links = nodes[package]["deps"]
                waiting += [d["pkg"] for d in links if any(k["kind"] is None for k in d["dep_kinds"])]
        found |= {i: packages[i] for i in seen if not packages[i]["name"].startswith("farser")}
    return sorted(found.values(), key=lambda p: (p["name"], p["version"]))


def license_texts(package: dict) -> list[str]:
    """Those the package comes with, or the one in licenses/ if it comes with none."""
    folder = Path(package["manifest_path"]).parent
    files = [
        f
        for f in sorted(folder.rglob("*"))
        if LICENSE_FILE.search(f.name)
        and f.is_file()
        and f.suffix not in NOT_LICENSES
        and not NOT_BUILT_IN & set(f.relative_to(folder).parts)
    ]
    apache = {f.parent for f in files if "APACHE" in f.name.upper()}
    files = [f for f in files if not (f.parent in apache and "MIT" in f.name.upper())]
    files = files or [f for f in [HERE / "licenses" / f"{package['name']}.txt"] if f.exists()]
    return [f.read_text(encoding="utf-8", errors="replace").strip() for f in files]


def main() -> None:
    packages = dependencies()
    own = [license_texts(p) for p in packages]
    by_repository = {p["repository"]: texts for p, texts in zip(packages, own) if p["repository"] and texts}

    used_by: dict[str, list[str]] = {}
    missing = []
    for package, texts in zip(packages, own):
        name = f"{package['name']} {package['version']}"
        texts = texts or by_repository.get(package["repository"], [])
        if not texts:
            missing.append(f"{name} ({package['license']}), {package['repository']}")
        for text in texts:
            used_by.setdefault(text, []).append(name)
    if missing:
        sys.exit("No license text. Put it in licenses/<name>.txt:\n" + "\n".join(missing))

    parts = [f"{'=' * 80}\n{', '.join(names)}\n{'-' * 80}\n{text}\n" for text, names in used_by.items()]
    cmaps = (HERE.parent / "external" / "bcmaps" / "LICENSE").read_text(encoding="utf-8").strip()
    header = HEADER + cmaps + "\n"
    (HERE / "LICENSE-THIRD-PARTY").write_text("\n".join([header, *parts]), encoding="utf-8")


if __name__ == "__main__":
    main()
