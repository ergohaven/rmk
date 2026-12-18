# RMK firmware releases and validation

Firmware builds and checks run locally. Pushes, including `v*` firmware tags,
and pull requests do not start repository workflows. Review PRs locally and run
the checks relevant to the change. Hosted build and validation workflows are
disabled; the release notification does not build anything.

## Build and package official firmware locally

Use a clean checkout of the exact source commit you intend to release. Prepare
firmware version metadata in the source first; an archive name cannot change the
version reported by its firmware. Use the public `MAJOR.MINOR` name unless a
patch version is explicitly intended. `0.4` below is the version in the source
when this command was introduced; replace it with the version in your checkout.

On Linux, install Python 3.11+ with `PyYAML==6.0.3`, the checkout's Rust toolchains
with `thumbv7em-none-eabihf`, `flip-link`, ARM GNU GCC/binutils and newlib, and
Clang/libclang. With non-system ARM toolchains, make the tools available on
`PATH` and set `BINDGEN_EXTRA_CLANG_ARGS` to the matching ARM newlib/GCC include
paths. Supply a trusted local copy of Microsoft's `uf2conv.py` and its sibling
`uf2families.json` from the same revision. The script records both SHA-256s;
it does not download tools or look for a connected keyboard.

```sh
python3 scripts/release_firmware.py --version 0.4 --plan
python3 scripts/release_firmware.py --version 0.4 \
  --uf2conv /path/to/uf2/uf2conv.py \
  --target-dir /path/to/cargo-cache \
  --output /path/to/new/rmk-v0.4
(cd /path/to/new/rmk-v0.4 && sha256sum --check SHA256SUMS.txt)
```

The plan is read-only. Add `--profile NAME` (for example `k03` or `k04_qube_mini`)
for a local test build of one complete pair or triple; its manifest is marked
incomplete. Use `--offline` when the locked Cargo dependencies are cached. Build
cache and output directories must be outside the checkout. The output parent
must exist, and the script will not replace an existing release directory.

The local builder reads the same matrix as the reusable firmware qualification
workflow: seven standalone pairs and seven Qube triples, all RMK/Rynk. It checks
the build version, flash origin and storage bounds and compares every UF2 with
its linked binary before writing 14 profile ZIPs (35 UF2 files), a manifest,
checksums and a README. ZIPs retain existing public names, original UF2 names,
`BUILD_COMMIT.txt` and per-UF2 checksums. Velvet standalone uses the right half
as main. No reset or migration utility is included. Phenom's distribution remains
QMK/Vial; manual RMK profiles, including Phenom and RMK/Vial, are not removed.
SM62 is not in this official matrix.

After verifying the files and hardware as appropriate, a maintainer can upload
the completed directory's assets to a GitHub Release manually. Check that the
intended tag points to `source_sha` in `manifest.json` before uploading. The
script does not create tags or releases, upload assets, or invoke Actions. A
published release still invokes the existing Discord notification.

## Separate Rust crate publication

The upstream `Publish`, Release PR, and user-config build workflows are disabled
on `ergohaven/rmk`. The crate publisher's definition remains guarded by both
reusable qualification graphs and the `crates-io` environment approval. Those
checks, OIDC, and release-app credentials have not been weakened. Publishing
crates is separate from preparing and uploading Ergohaven keyboard ZIPs.

## Local checks

```sh
python3 -B -m unittest discover -s .github/scripts -p 'test_*.py'
./scripts/check_ergohaven_profile.sh
python3 scripts/test_ergohaven_unlock_keys.py
git diff --check
```

See the [repository guidelines](../AGENTS.md) for focused Rust checks. The local
contract suite does not establish hosted compilation or hardware acceptance.
If repository rules require formerly automatic check contexts, those rules must
be reconciled separately before relying on this setup for merges.
