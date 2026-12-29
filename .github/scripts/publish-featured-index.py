#!/usr/bin/env python3
"""Sign plugins/featured.toml and publish it for aoe builds already in use.

    python3 .github/scripts/publish-featured-index.py --publish --repo <owner/repo>
    python3 .github/scripts/publish-featured-index.py --check <base ref>
    python3 .github/scripts/publish-featured-index.py --self-test

`--publish` needs main's full history, `gh`, `openssl` and the private key as PEM in
FEATURED_INDEX_KEY. `--check` says whether the working tree's index keeps the rules
below against the one at <base ref>, and whether this build trusts a key.

A host merges the list compiled into its build with the last one it fetched, and
either may be the older one. That is only right while a pinned version keeps its
hash and a withdrawal is permanent, so `problems` refuses any other change.
"""
import argparse
import base64
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

INDEX = "plugins/featured.toml"
KEYS = Path("src/plugin/featured_remote.rs")
RELEASE = "featured-index"
ASSET = "featured-index-v1.json"
MAX_BYTES = 1024 * 1024  # Hosts refuse a larger download (featured_remote.rs).
# The syntax `semver::Version::parse` accepts, or no install would pick the version.
_NUMBER = r"(0|[1-9]\d*)"
_PRE = r"(0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(
    rf"{_NUMBER}\.{_NUMBER}\.{_NUMBER}(-{_PRE}(\.{_PRE})*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?", re.ASCII)
PEM = re.compile(r"-----BEGIN PUBLIC KEY-----.*?-----END PUBLIC KEY-----\n?", re.S)


def listed(text):
    """The part of the index that a signed list carries."""
    return {
        plugin: {"source": e["source"], "versions": e.get("versions", {}), "revoked": sorted(e.get("revoked", []))}
        for plugin, e in tomllib.loads(text).get("plugins", {}).items()
    }


def problems(old, new):
    """Why hosts that know `old` could not merge `new` correctly."""
    found = []
    for plugin, was in old.items():
        now = new.get(plugin)
        if now is None or now["source"] != was["source"]:
            found.append(f"{plugin} was removed or changed its source; keep its entry and revoke its versions")
            continue
        for version, tree in was["versions"].items():
            if version not in now["versions"] and version not in now["revoked"]:
                found.append(f"{plugin} {version} is no longer pinned; list it in `revoked`")
            elif now["versions"].get(version, tree) != tree:
                found.append(f"{plugin} {version} changed its hash; pin a new version instead")
        found += [f"{plugin} {v} was revoked, which is permanent; pin a new version instead"
                  for v in was["revoked"] if v not in now["revoked"]]
    found += [f"{plugin} {v} is not a full version such as 1.0.0, so no install would pick it"
              for plugin, e in new.items() for v in e["versions"] if not VERSION.fullmatch(v)]
    found += [f"{plugin} {v} is both pinned and revoked"
              for plugin, e in new.items() for v in e["revoked"] if v in e["versions"]]
    return found


def run(*command, **kwargs):
    return subprocess.run(command, check=True, capture_output=True, **kwargs).stdout


def sign(payload, key, trusted):
    """The envelope of `payload`, once a key in `trusted` verifies it."""
    with tempfile.TemporaryDirectory() as temp:
        temp = Path(temp)
        (temp / "payload").write_bytes(payload)
        # On stdin, so the private key never reaches the disk.
        signature = run("openssl", "dgst", "-sha256", "-sign", "/dev/stdin", str(temp / "payload"), input=key.encode())
        (temp / "signature").write_bytes(signature)
        for public in trusted:
            (temp / "public").write_text(public)
            if subprocess.run(["openssl", "dgst", "-sha256", "-verify", str(temp / "public"), "-signature",
                               str(temp / "signature"), str(temp / "payload")], capture_output=True).returncode == 0:
                break
        else:
            raise SystemExit(f"::error::FEATURED_INDEX_KEY matches no public key in {KEYS}")
    encode = lambda data: base64.b64encode(data).decode()
    envelope = json.dumps({"payload": encode(payload), "signature": encode(signature)})
    if len(envelope) > MAX_BYTES:
        raise SystemExit(f"::error::the signed list is {len(envelope)} bytes, above the {MAX_BYTES} that hosts accept")
    return envelope


def published(repo):
    """The payload hosts fetch now, or None before the first one."""
    assets = json.loads(run("gh", "release", "view", RELEASE, "--repo", repo, "--json", "assets"))["assets"]
    if not any(a["name"] == ASSET for a in assets):
        return None
    envelope = json.loads(run("gh", "release", "download", RELEASE, "--repo", repo, "--pattern", ASSET, "--output", "-"))
    return json.loads(base64.b64decode(envelope["payload"]))


def trusted_keys():
    return PEM.findall(KEYS.read_text().split("#[cfg(test)]")[0])


def publish(repo):
    trusted = trusted_keys()
    new = {"serial": int(run("git", "rev-list", "--count", "--first-parent", "HEAD")), "plugins": listed(Path(INDEX).read_text())}
    old = published(repo)
    if old:
        found = problems(old["plugins"], new["plugins"])
        # An equal serial is the same list, signed again after a key rotation.
        if new["serial"] < old["serial"]:
            found.append(f"serial {new['serial']} is below the published {old['serial']}")
        if found:
            print("\n".join(f"::error::{p}" for p in found))
            return 1
    envelope = sign(json.dumps(new, sort_keys=True).encode(), os.environ["FEATURED_INDEX_KEY"], trusted)
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / ASSET
        path.write_text(envelope)
        run("gh", "release", "upload", RELEASE, str(path), "--repo", repo, "--clobber")
    print(f"Published list {new['serial']}.")
    return 0


def check(base):
    found = problems(listed(run("git", "show", f"{base}:{INDEX}").decode()), listed(Path(INDEX).read_text()))
    errors = [f"::error file={INDEX}::{p}" for p in found]
    # A build without a key that parses can never take a list, and nothing else would say so.
    keys = trusted_keys()
    if not keys:
        errors.append(f"::error file={KEYS}::PUBLIC_KEYS is empty; add the public key of the featured-index environment")
    for key in keys:
        if subprocess.run(["openssl", "pkey", "-pubin", "-noout"], input=key.encode(), capture_output=True).returncode:
            errors.append(f"::error file={KEYS}::a key in PUBLIC_KEYS does not parse")
    print("\n".join(errors) or "ok")
    return 1 if errors else 0


def self_test():
    entry = lambda versions, revoked=(), source="gh:o/a": {"a": {"source": source, "versions": versions, "revoked": list(revoked)}}
    old = entry({"1.0.0": "x", "1.1.0": "y"}, ["0.9.0"])
    cases = [
        ("a new pin", entry({"1.0.0": "x", "1.1.0": "y", "1.2.0": "z"}, ["0.9.0"]), None),
        ("a withdrawal", entry({"1.0.0": "x"}, ["0.9.0", "1.1.0"]), None),
        ("a pin dropped without one", entry({"1.0.0": "x"}, ["0.9.0"]), "1.1.0 is no longer pinned"),
        ("a moved hash", entry({"1.0.0": "x", "1.1.0": "z"}, ["0.9.0"]), "1.1.0 changed its hash"),
        ("a reinstated version", entry({"0.9.0": "w", "1.0.0": "x", "1.1.0": "y"}), "0.9.0 was revoked"),
        ("pinned and revoked", entry({"1.0.0": "x", "1.1.0": "y"}, ["0.9.0", "1.0.0"]), "both pinned and revoked"),
        ("another source", entry({"1.0.0": "x", "1.1.0": "y"}, ["0.9.0"], "gh:o/b"), "changed its source"),
        ("a partial version", entry({"1.0.0": "x", "1.1.0": "y", "1.2": "z"}, ["0.9.0"]), "1.2 is not a full version"),
        ("a leading zero", entry({"1.0.0": "x", "1.1.0": "y", "1.2.0-01": "z"}, ["0.9.0"]), "1.2.0-01 is not a full version"),
        ("a prerelease", entry({"1.0.0": "x", "1.1.0": "y", "1.2.0-rc.1+b.01": "z"}, ["0.9.0"]), None),
        ("a removed plugin", {}, "was removed"),
    ]
    bad = [f"{name}: {got}" for name, new, want in cases
           if (got := problems(old, new)) and want is None or want is not None and not any(want in p for p in got)]
    key = run("openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256").decode()
    public = run("openssl", "pkey", "-pubout", input=key.encode()).decode()
    if base64.b64decode(json.loads(sign(b"{}", key, [public]))["payload"]) != b"{}":
        bad.append("the envelope does not carry its payload")
    try:
        sign(b"{}", key, PEM.findall(KEYS.read_text()))
        bad.append("a key that no build trusts signed a list")
    except SystemExit:
        pass
    try:
        sign(b"x" * MAX_BYTES, key, [public])
        bad.append("a list too large for hosts was signed")
    except SystemExit:
        pass
    print("\n".join(bad) or "ok")
    return 1 if bad else 0


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--publish", action="store_true")
    p.add_argument("--repo")
    p.add_argument("--check", metavar="BASE_REF")
    p.add_argument("--self-test", action="store_true")
    a = p.parse_args()
    if a.self_test:
        return self_test()
    if a.check:
        return check(a.check)
    if a.publish and a.repo:
        return publish(a.repo)
    p.error("give --publish with --repo, --check or --self-test")


if __name__ == "__main__":
    sys.exit(main())
