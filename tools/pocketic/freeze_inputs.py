#!/usr/bin/env python3
"""Freeze the integration source and fixture inputs before starting a build."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parents[2]
PRODUCTION = ("Cargo.toml", "Cargo.lock", "crates/minter", "crates/xrpl-core")
FIXTURES = (
    "ledger/.ic-commit",
    "ledger/ledger.did",
    "tools/pocketic/Cargo.toml",
    "tools/pocketic/Cargo.lock",
    "tools/pocketic/freeze_inputs.py",
    "tools/run-pocketic-e2e.sh",
    "tools/testnet/deposit/capture.json",
    "tools/testnet/reserve/capture-466184.json",
)


def git(*args):
    return subprocess.check_output(["git", "-c", "color.ui=false", *args], cwd=ROOT)


def inputs(evidence_id):
    listed = git("ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *PRODUCTION)
    paths = {Path(path) for path in listed.decode().split("\0") if path}
    paths = {path for path in paths if (ROOT / path).exists()}
    paths.update(map(Path, FIXTURES))
    if evidence_id in ("xrp23", "xrp26", "xrp30", "xrp32", "xrp39"):
        paths.add(Path("tools/pocketic/run_reserve_snapshot.sh"))
    if evidence_id in ("xrp32", "xrp39"):
        paths.add(Path("tools/pocketic/fixtures/lost_mint_reply.rs"))
    paths.update(path.relative_to(ROOT) for path in (ROOT / "tools/pocketic/tests").rglob("*.rs"))
    return sorted(paths)


def read_source(path):
    full_path = ROOT / path
    if not full_path.is_file() or full_path.resolve() != full_path:
        raise SystemExit(f"Expected a regular source file: {path}")
    return full_path.read_bytes()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def freeze(destination, archive, evidence_id):
    destination.mkdir(mode=0o700, exist_ok=False)
    revision = git("rev-parse", "HEAD").decode().strip()
    diff = git("diff", "--binary", "HEAD", "--", *PRODUCTION)
    source_paths = inputs(evidence_id)
    hashes = {}
    for path in source_paths:
        data = read_source(path)
        staged = destination / path
        staged.parent.mkdir(parents=True, exist_ok=True)
        staged.write_bytes(data)
        hashes[path.as_posix()] = digest(data)

    if (
        revision != git("rev-parse", "HEAD").decode().strip()
        or diff != git("diff", "--binary", "HEAD", "--", *PRODUCTION)
        or source_paths != inputs(evidence_id)
        or any(hashes[path.as_posix()] != digest(read_source(path)) for path in source_paths)
    ):
        raise SystemExit("Build inputs changed during the snapshot. Nothing has been built.")

    (destination / f"{evidence_id}-production.diff").write_bytes(diff)
    manifest = {
        "source_head": revision,
        "tracked_production_diff_sha256": digest(diff),
        "files_sha256": hashes,
    }
    metadata = destination / f"{evidence_id}-inputs.json"
    metadata.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    print(f"Source HEAD {revision}")
    print(f"Tracked build input diff SHA256 {digest(diff)}")
    print(f"Frozen source manifest SHA256 {digest(metadata.read_bytes())}")
    for path, checksum in hashes.items():
        print(f"input {checksum} {path}")

    if archive:
        with tarfile.open(archive, "x:gz") as bundle:
            for file in sorted(destination.rglob("*")):
                if file.is_file():
                    bundle.add(file, arcname=file.relative_to(destination))
        with archive.open("rb") as bundle:
            print(f"Frozen source archive SHA256 {hashlib.file_digest(bundle, 'sha256').hexdigest()} {archive}")


def freeze_upgrade_inputs(destination, archive):
    baselines = (
        (
            "xrp32-2026-12-13-inputs.tar.gz",
            "4e11babdde2cece6f37f9f452a976861da9efede1732d230c0cade56976842c2",
            destination.parent / "legacy-source",
        ),
        (
            "xrp39-2026-12-13-integrated-inputs.tar.gz",
            "47ffe2c3576ff3aa9cb4eb45173b1eea9620e20c0bffbef93b41b25feacd3d8d",
            destination,
        ),
    )
    for name, expected, target in baselines:
        path = ROOT / "tools/pocketic/evidence" / name
        with path.open("rb") as source:
            if hashlib.file_digest(source, "sha256").hexdigest() != expected:
                raise SystemExit(f"Frozen baseline hash mismatch: {path}")
            source.seek(0)
            with tarfile.open(fileobj=source, mode="r:gz") as bundle:
                for member in bundle:
                    path_in_bundle = Path(member.name)
                    if not member.isfile() or path_in_bundle.is_absolute() or ".." in path_in_bundle.parts:
                        raise SystemExit(f"Unexpected baseline archive member: {member.name}")
                target.mkdir(mode=0o700, exist_ok=False)
                bundle.extractall(target)
        print(f"Frozen baseline SHA256 {expected} {name}")

    overlay = (
        "tools/pocketic/freeze_inputs.py",
        "tools/pocketic/run_reserve_snapshot.sh",
        "tools/pocketic/tests/common/mod.rs",
        "tools/pocketic/tests/lost_mint_reply.rs",
        "tools/pocketic/tests/lost_mint_reply/legacy_pending_upgrade.rs",
    )
    files = {name: read_source(Path(name)) for name in overlay}
    if any(data != read_source(Path(name)) for name, data in files.items()):
        raise SystemExit("Upgrade harness changed during the snapshot. Nothing has been built.")
    manifest = {
        "baseline_archives_sha256": {name: checksum for name, checksum, _ in baselines},
        "overlay_sha256": {name: digest(data) for name, data in files.items()},
    }
    files["xrp41-inputs.json"] = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
    for name, data in files.items():
        staged = destination / name
        staged.parent.mkdir(parents=True, exist_ok=True)
        staged.write_bytes(data)
        print(f"XRP-41 harness input {digest(data)} {name}")
    if archive:
        with tarfile.open(archive, "x:gz") as bundle:
            for name in files:
                bundle.add(destination / name, arcname=name)
        with archive.open("rb") as bundle:
            print(f"Frozen upgrade harness archive SHA256 {hashlib.file_digest(bundle, 'sha256').hexdigest()} {archive}")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("destination", type=Path)
    cli.add_argument("archive", nargs="?", type=Path)
    cli.add_argument("--evidence-id", choices=("xrp19", "xrp23", "xrp26", "xrp30", "xrp32", "xrp39", "xrp41"), default="xrp19")
    options = cli.parse_args()
    if options.evidence_id == "xrp41":
        freeze_upgrade_inputs(options.destination, options.archive)
    else:
        freeze(options.destination, options.archive, options.evidence_id)
