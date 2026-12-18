"""Stage the pinned RedSuite release assets for validator CI."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path


RELEASES = "https://github.com/magicblock-labs/redsuite/releases/download"
DIST = Path("redsuite-dist")
PLATFORMS = {
    ("Linux", "X64"): ("x86_64-unknown-linux-gnu", "libyellowstone_grpc_geyser.so"),
    ("macOS", "ARM64"): ("aarch64-apple-darwin", "libyellowstone_grpc_geyser.dylib"),
}


def extract_asset(release, name, directory, *members, optional=False):
    archive = directory / f"{name}.tar.gz"
    sidecar = archive.with_suffix(".gz.sha256")
    print(f"Downloading {archive.name} from RedSuite {release}", flush=True)
    for file in (archive, sidecar):
        result = subprocess.run(
            [
                "curl", "--fail", "--silent", "--show-error", "--location",
                "--retry", "3",
                "--output", str(file), "--write-out", "%{http_code}",
                f"{RELEASES}/{release}/{file.name}",
            ],
            stdout=subprocess.PIPE,
            text=True,
        )
        # A missing runner can be rebuilt; a bad download must not be hidden.
        if optional and result.returncode and result.stdout == "404":
            return False
        result.check_returncode()

    fields = sidecar.read_text(encoding="utf-8").split(maxsplit=1)
    with archive.open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    if not fields or fields[0] != digest:
        sys.exit(f"Checksum mismatch for {archive.name}")
    subprocess.run(["tar", "-xzf", archive, "-C", directory, *members], check=True)
    return True


def install_runtime(release, name, plugin_name, directory):
    runtime = DIST / "runtime"
    validator = runtime / "bin/solana-test-validator"
    plugin = runtime / "yellowstone-plugin"
    if (
        validator.is_file()
        and os.access(validator, os.X_OK)
        and plugin.is_file()
        and plugin.stat().st_size
    ):
        return

    # Take both binaries from one release: the Geyser interface is version-specific.
    source = Path(name)
    validator_asset = source / "agave/bin/solana-test-validator"
    plugin_asset = source / "yellowstone" / plugin_name
    extract_asset(release, name, directory, validator_asset, plugin_asset)
    validator.parent.mkdir(parents=True, exist_ok=True)
    (directory / validator_asset).replace(validator)
    (directory / plugin_asset).replace(plugin)


def install_fixtures(fixtures, directory):
    name = f"redsuite-fixtures-{fixtures['version']}"
    extract_asset(fixtures["release"], name, directory, name)
    destination = DIST / "fixtures"
    if destination.exists():
        shutil.rmtree(destination)
    (directory / name).replace(destination)


def install_runner(platform, directory):
    ref = os.environ["REDSUITE_REF"]
    if not ref.startswith("refs/tags/"):
        return False

    release = ref.removeprefix("refs/tags/")
    name = f"redsuite-runner-{release}-{platform}"
    root = Path(name)
    manifest_path = root / "manifest.json"
    executable = root / "bin/redsuite"
    if not extract_asset(release, name, directory, manifest_path, executable, optional=True):
        print("Published RedSuite runner not available; checking the build cache")
        return False
    with (directory / manifest_path).open(encoding="utf-8") as file:
        manifest = json.load(file)
    expected = {
        "kind": "runner",
        "revision": os.environ["REDSUITE_REVISION"],
        "platform": platform,
    }
    if any(manifest.get(field) != value for field, value in expected.items()):
        sys.exit("RedSuite runner manifest does not match the pinned revision and platform")
    runner = directory / executable
    runner.chmod(0o755)
    runner.replace(DIST / "redsuite")
    return True


def main():
    platform, plugin = PLATFORMS[os.environ["RUNNER_OS"], os.environ["RUNNER_ARCH"]]
    with Path("redsuite/shared/components.toml").open("rb") as file:
        components = tomllib.load(file)
    runtime = components["runtime"]
    release = runtime["release"]
    name = f"redsuite-runtime-{runtime['version']}-{platform}"

    command = sys.argv[1]
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        if command == "runtime-key":
            print(f"key=redsuite-runtime-v1-{release}-{name}", file=output)
            return
        if command != "install":
            sys.exit(f"Unknown RedSuite asset command: {command}")

        DIST.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=DIST.resolve()) as temp:
            directory = Path(temp)
            install_runtime(release, name, plugin, directory)
            install_fixtures(components["fixtures"], directory)
            if install_runner(platform, directory):
                print("runner=true", file=output)


if __name__ == "__main__":
    main()
