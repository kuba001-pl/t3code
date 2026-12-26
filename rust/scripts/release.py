#!/usr/bin/env python3
"""Builds a release of T3 Code from files on this machine: a folder with everything in it, its
archive, and the signed manifests an update reads (see crates/t3-server/src/host/release.rs).
Nothing is downloaded or published.

  release.py --out <dir> --web <built web client> --src <T3 checkout with dependencies>
             [--bin <dir with t3 and t3-desktop>] [--workers <node-worker build>] [--node <node>]
             [--channel stable|nightly|preview] [--key <Ed25519 private key, PEM>] [--level 19]
             [--notes <Markdown file>]

The notes are what the app shows of an update. The manifest keeps those of the releases before it,
which it takes from the channel's last manifest beside --out.

The executables have to be built for the release, since they carry its version, the address of its
updates and the key that checks them:

  T3_RELEASE_VERSION=1.2.3 T3_RELEASE_BASE_URL=https://... T3_RELEASE_PUBLIC_KEY=<base64> \\
    cargo build --release --bin t3 --bin t3-desktop
  release.py --public-key <private key, PEM>      prints that public key

What is in the folder, on every platform:

  t3, t3-desktop          the server with the command line, and the app that starts it
  client/                 the web client the server serves
  speech-libraries/       transcribe-cpp and ONNX Runtime (another package per platform)
  node/bin/node           Node, for Workflows and Cursor only, started when they are used
  node-worker/            what it runs
  share/                  the entry and the icons of a Linux application menu
  install.sh              puts it into the T3 home, where updates go, and into the menu
  licenses/               of everything above
  CONTENTS.json           the version and every file

On macOS the same files go into `T3 Code.app/Contents/{MacOS,Resources}` with an Info.plist, and
both executables are signed and notarised. On Windows the executables end in .exe, take their icon
from assets/prod/t3-black-windows.ico and are signed. Neither is built here.
"""

import argparse
import base64
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RUST = ROOT / "rust"
ICONS = {512: "icon-512x512", 192: "icon-192x192", 32: "favicon-32x32", 16: "favicon-16x16"}
APP_ID = "t3code"
NOTES_KEPT = 20
DESKTOP_ENTRY = f"""[Desktop Entry]
Type=Application
Name=T3 Code
Comment=A minimal GUI for coding agents
Exec=t3-desktop %U
Icon={APP_ID}
Terminal=false
Categories=Development;
StartupWMClass={APP_ID}
"""


def run(*command, **options):
    return subprocess.run([str(part) for part in command], check=True, **options)


def public_key(key):
    der = run("openssl", "pkey", "-in", key, "-pubout", "-outform", "DER", capture_output=True)
    return base64.b64encode(der.stdout[-32:]).decode()


def is_licence(name):
    return re.match(r"(?i)(un)?licen[cs]e|copying|notice|copyright|ofl", name) is not None


def licence_texts(folder):
    """The licence files of a package, wherever it keeps them near its root."""
    found = [path for path in sorted(folder.iterdir()) if is_licence(path.name)]
    files = [path for path in found if path.is_file()]
    for path in found:
        if path.is_dir():
            files += [child for child in sorted(path.rglob("*")) if child.is_file()]
    return [path.read_text(errors="replace").strip() for path in files]


def write_licences(title, packages, to):
    """`packages`: (name, version, declared licence, texts). Equal texts are printed once."""
    by_text, without = {}, []
    packages = sorted(packages)
    for name, version, declared, texts in packages:
        label = f"{name} {version} ({declared})"
        if not texts:
            without.append(label)
        for text in texts:
            by_text.setdefault(text, []).append(label)
    with to.open("w") as out:
        out.write(f"{title}\n\n")
        if without:
            out.write("Packages that come without a licence file, under the licence they name:\n")
            out.writelines(f"  {label}\n" for label in without)
            out.write("\n")
        for text, labels in sorted(by_text.items(), key=lambda item: item[1]):
            out.write("=" * 80 + "\n")
            out.writelines(f"{label}\n" for label in labels)
            out.write("-" * 80 + f"\n{text}\n\n")
    return len(packages), without


def rust_packages():
    """Every crate linked into the two executables; build tools are not part of them."""
    host = run("rustc", "-vV", capture_output=True, text=True).stdout
    host = re.search(r"^host: (.*)$", host, re.M)[1]
    metadata = run(
        "cargo", "metadata", "--format-version=1", "--offline", "--locked",
        "--filter-platform", host, cwd=RUST, capture_output=True, text=True,
    ).stdout
    metadata = json.loads(metadata)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    roots = [id for id, it in packages.items() if it["name"] in ("t3-server", "t3-desktop")]
    seen, todo = set(), roots
    while todo:
        id = todo.pop()
        if id in seen:
            continue
        seen.add(id)
        for dependency in nodes[id]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                todo.append(dependency["pkg"])
    own = set(metadata["workspace_members"])
    for id in seen - own:
        package = packages[id]
        folder = Path(package["manifest_path"]).parent
        texts = licence_texts(folder)
        if package["license_file"]:
            text = (folder / package["license_file"]).resolve()
            if text.is_file():
                texts.append(text.read_text(errors="replace").strip())
        licence = package["license"] or "see its file"
        yield package["name"], package["version"], licence, list(dict.fromkeys(texts))


def npm_packages(start):
    """The packages `start` needs at run time, as pnpm installed them."""
    seen, todo = {}, [start.resolve()]
    while todo:
        folder = todo.pop()
        if folder in seen:
            continue
        manifest = json.loads((folder / "package.json").read_text())
        seen[folder] = manifest
        names = [*manifest.get("dependencies", {}), *manifest.get("optionalDependencies", {})]
        for name in names:
            for parent in [folder, *folder.parents]:
                found = parent / "node_modules" / name
                if (found / "package.json").is_file():
                    todo.append(found.resolve())
                    break
    for folder, manifest in seen.items():
        if manifest.get("name", "").startswith("@t3tools/") or folder == start.resolve():
            continue
        licence = manifest.get("license") or "see its file"
        yield manifest["name"], manifest.get("version", ""), str(licence), licence_texts(folder)


def copy_speech_libraries(src, to, licences):
    store = src / "node_modules" / ".pnpm"
    [transcribe] = store.glob("@transcribe-cpp+linux-x64-*/node_modules/@transcribe-cpp/*")
    [onnx] = store.glob("onnxruntime-node@*/node_modules/onnxruntime-node")
    to.mkdir()
    for path in [*transcribe.glob("*.so"), transcribe / "contract.json"]:
        shutil.copyfile(path, to / path.name)
    [runtime] = (onnx / "bin").glob("napi-*/linux/x64/libonnxruntime.so.1")
    shutil.copyfile(runtime, to / runtime.name)
    shutil.copytree(transcribe / "licenses", licences / "transcribe-cpp")
    common = {path.name: path for path in onnx.iterdir() if is_licence(path.name)}
    (licences / "onnxruntime").mkdir()
    for name, path in common.items():
        shutil.copyfile(path, licences / "onnxruntime" / name)
    if not common:
        shutil.copyfile(
            RUST / "scripts" / "licenses" / "onnxruntime.LICENSE",
            licences / "onnxruntime" / "LICENSE",
        )


def files_of(folder):
    return sorted(path for path in folder.rglob("*") if path.is_file() or path.is_symlink())


def size_of(folder):
    if folder.is_file():
        return folder.stat().st_size
    return sum(path.stat().st_size for path in files_of(folder))


def build(options):
    binaries = Path(options.bin)
    shown = run(binaries / "t3", "--version", capture_output=True, text=True).stdout
    version = shown.strip().rsplit(" ", 1)[-1].removeprefix("v")
    target = f"linux-{ {'x86_64': 'x64', 'aarch64': 'arm64'}[platform.machine()] }"
    stem = f"t3-{version}-{target}"
    out = Path(options.out).resolve() / version
    folder = out / stem
    if folder.exists():
        sys.exit(f"release.py: {folder} is already there")
    folder.mkdir(parents=True)
    src = Path(options.src).resolve()

    for name in ("t3", "t3-desktop"):
        shutil.copyfile(binaries / name, folder / name)
        run("strip", folder / name)
        (folder / name).chmod(0o755)
    brand = "nightly" if options.channel == "nightly" else "production"
    stage = RUST / "scripts" / "stage-client.sh"
    run(stage, "--from", options.web, "--brand", brand, folder)

    licences = folder / "licenses"
    licences.mkdir()
    shutil.copyfile(ROOT / "LICENSE", licences / "T3-CODE.txt")
    shutil.copyfile(ROOT / "TRADEMARK.md", licences / "T3-CODE-TRADEMARK.md")
    assets = RUST / "crates"
    extra = {
        "Inter-OFL.txt": assets / "t3-desktop/assets/fonts/LICENSE-Inter",
        "KaTeX-fonts-OFL.txt": assets / "t3-desktop/assets/fonts/katex/OFL.txt",
        "math-scripts.txt": assets / "t3-server/assets/math/LICENSES",
        "Playwright-NOTICE.txt": assets / "t3-server/assets/browser/NOTICE-PLAYWRIGHT",
    }
    for name, path in extra.items():
        shutil.copyfile(path, licences / name)
    count, without = write_licences(
        "Rust crates in t3 and t3-desktop", rust_packages(), licences / "RUST-CRATES.txt"
    )
    print(f"{count} crates, {len(without)} of them without a licence file")
    count, without = write_licences(
        "npm packages the web client is built from",
        npm_packages(src / "apps" / "web"),
        licences / "WEB-CLIENT.txt",
    )
    print(f"{count} npm packages, {len(without)} of them without a licence file")
    copy_speech_libraries(src, folder / "speech-libraries", licences)

    if options.workers:
        shutil.copytree(options.workers, folder / "node-worker", symlinks=False)
        node = Path(options.node).resolve()
        (folder / "node" / "bin").mkdir(parents=True)
        shutil.copyfile(node, folder / "node" / "bin" / "node")
        run("strip", folder / "node" / "bin" / "node")
        (folder / "node" / "bin" / "node").chmod(0o755)
        shutil.copyfile(node.parents[1] / "LICENSE", licences / "NODE.txt")
        write_licences(
            "npm packages the Workflows and Cursor workers are built from",
            npm_packages(src / "apps" / "server"),
            licences / "NODE-WORKERS.txt",
        )

    share = folder / "share"
    (share / "applications").mkdir(parents=True)
    (share / "applications" / f"{APP_ID}.desktop").write_text(DESKTOP_ENTRY)
    icons = "nightly/nightly-web" if brand == "nightly" else "prod/t3-black-web"
    for size, name in ICONS.items():
        place = share / "icons" / "hicolor" / f"{size}x{size}" / "apps"
        place.mkdir(parents=True)
        shutil.copyfile(ROOT / "assets" / f"{icons}-{name}.png", place / f"{APP_ID}.png")

    shutil.copy(RUST / "scripts" / "install.sh", folder / "install.sh")

    names = [str(path.relative_to(folder)) for path in files_of(folder)]
    contents = json.dumps({"version": version, "target": target, "files": names}, indent=1)
    (folder / "CONTENTS.json").write_text(contents + "\n")
    for part in sorted(folder.iterdir(), key=size_of, reverse=True):
        print(f"{size_of(part) / 1e6:9.1f} MB  {part.name}")

    archive = pack(folder, out / f"{stem}.tar.zst", options.level)
    entry = {
        "file": archive.name,
        "size": archive.stat().st_size,
        "unpackedSize": size_of(folder),
        "sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
    }
    print(f"{entry['unpackedSize'] / 1e6:.1f} MB unpacked, {entry['size'] / 1e6:.1f} MB packed")
    newest = out.parent / f"{options.channel}.json"
    manifest = {
        "version": version,
        "archives": {target: entry},
        "databaseMigration": migration_of(folder / "t3"),
        "releaseDate": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "notes": notes(version, options.notes, newest),
    }
    manifest = json.dumps(manifest, indent=1) + "\n"
    for path in (out / "release.json", newest):
        path.write_text(manifest)
        if options.key:
            sign(path, options.key)
    print(archive)


def migration_of(server):
    """The newest database migration this server knows, which a change of the track compares."""
    answer = json.loads(run(server, "__service-preflight", capture_output=True).stdout)
    return answer["databaseMigration"]


def notes(version, own, newest):
    before = json.loads(newest.read_text()).get("notes", []) if newest.is_file() else []
    before = [note for note in before if note["version"] != version]
    own = [{"version": version, "note": Path(own).read_text()}] if own else []
    return (own + before)[:NOTES_KEPT]


def pack(folder, archive, level):
    """The same files give the same archive: no times, owners or order of this machine."""

    def plain(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = ""
        entry.mtime = 0
        entry.mode = 0o755 if entry.isdir() or entry.mode & 0o111 else 0o644
        return entry

    packed = subprocess.Popen(
        ["zstd", f"-{level}", "-T4", "-q", "-f", "-o", str(archive)], stdin=subprocess.PIPE
    )
    with tarfile.open(fileobj=packed.stdin, mode="w|", dereference=True) as tar:
        for path in files_of(folder):
            name = f"{folder.name}/{path.relative_to(folder)}"
            tar.add(path, name, recursive=False, filter=plain)
    packed.stdin.close()
    if packed.wait() != 0:
        sys.exit("release.py: zstd failed")
    return archive


def sign(path, key):
    signature = run(
        "openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", path, capture_output=True
    ).stdout
    Path(f"{path}.sig").write_text(base64.b64encode(signature).decode() + "\n")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--public-key")
    parser.add_argument("--out")
    parser.add_argument("--web")
    parser.add_argument("--src")
    parser.add_argument("--bin", default=RUST / "target" / "release")
    parser.add_argument("--workers")
    parser.add_argument("--node", default=shutil.which("node"))
    parser.add_argument("--channel", default="stable", choices=["stable", "nightly", "preview"])
    parser.add_argument("--key")
    parser.add_argument("--notes")
    parser.add_argument("--level", type=int, default=19)
    options = parser.parse_args()
    if options.public_key:
        print(public_key(options.public_key))
    elif options.out and options.web and options.src:
        os.umask(0o022)
        build(options)
    else:
        parser.error("--out, --web and --src are needed")


main()
