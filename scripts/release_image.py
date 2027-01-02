#!/usr/bin/env python3
"""Give the image that CI published for a commit its release tags.

Usage: scripts/release_image.py IMAGE COMMIT [--wait MINUTES]
  e.g. scripts/release_image.py ghcr.io/owner/mudcroft "$GITHUB_SHA"

Used by .github/workflows/release.yml. The tags come from
DOCKER_METADATA_OUTPUT_JSON (docker/metadata-action). CI publishes
IMAGE:sha-<commit> only after every job has passed on main, so an image
with that name is a tested one; this waits for it if CI is still running.

Requirements: docker with buildx. Python standard library only.
"""

import argparse
import json
import os
import subprocess
import sys
import time

IMAGETOOLS = ["docker", "buildx", "imagetools"]
REVISION = "org.opencontainers.image.revision"
POLL_SECONDS = 15


def inspect(ref: str, field: str) -> dict | None:
    """A field of an image in the registry, or None if it has no such image."""
    result = subprocess.run(
        [*IMAGETOOLS, "inspect", ref, "--format", "{{json .%s}}" % field],
        capture_output=True,
        text=True,
    )
    return json.loads(result.stdout) if result.returncode == 0 else None


def digest_of(ref: str) -> str | None:
    return (inspect(ref, "Manifest") or {}).get("digest")


def wait_for_digest(ref: str, minutes: float) -> str:
    deadline = time.monotonic() + minutes * 60
    while (digest := digest_of(ref)) is None:
        if time.monotonic() >= deadline:
            sys.exit(f"::error::no image {ref}: has CI passed on main?")
        print(f"waiting for CI to publish {ref}", flush=True)
        time.sleep(POLL_SECONDS)
    return digest


def check_commit(ref: str, commit: str) -> None:
    """The short name could belong to another commit: the image says which."""
    platforms = inspect(ref, "Image") or {}
    found = {
        image.get("config", {}).get("Labels", {}).get(REVISION)
        for image in platforms.values()
    }
    if found != {commit}:
        sys.exit(f"::error::{ref} was built from {found}, not {commit}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("image")
    parser.add_argument("commit")
    parser.add_argument("--wait", type=float, default=30, metavar="MINUTES")
    args = parser.parse_args()
    tags = json.loads(os.environ["DOCKER_METADATA_OUTPUT_JSON"])["tags"]
    if not tags:
        sys.exit("::error::no tags to give")

    digest = wait_for_digest(f"{args.image}:sha-{args.commit[:7]}", args.wait)
    # By digest from here on, so that it is the image just checked
    tested = f"{args.image}@{digest}"
    check_commit(tested, args.commit)
    names = [f"--tag={tag}" for tag in tags]
    subprocess.run([*IMAGETOOLS, "create", *names, tested], check=True)

    for tag in tags:
        # The same digest keeps its build attestation valid
        if digest_of(tag) != digest:
            sys.exit(f"::error::{tag} is not {digest}")
        print(f"{tag} is {digest}")


if __name__ == "__main__":
    main()
