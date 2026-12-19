#!/usr/bin/env python3
"""Build and package Ergohaven RMK firmware locally. Never tags or publishes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import tempfile
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

import yaml

# Do not dirty the checkout before the release source guard runs.
sys.dont_write_bytecode = True
from firmware_checkpoints import Checkpoints, checkpoint_root, fingerprint, tools_identity

ROOT = Path(__file__).resolve().parents[1]
MATRIX = '.github/workflows/build.yml'
TARGET = 'thumbv7em-none-eabihf'
FAMILY = 0xADA52840
K04_ASSET = {
    'k04_series_k04': 'k04', 'k04_series_mini': 'k04-mini', 'k04_series_micro': 'k04-micro',
    'k04_qube_k04': 'k04-qube', 'k04_qube_mini': 'k04-mini-qube', 'k04_qube_micro': 'k04-micro-qube',
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def checksum_file(entries):
    return ''.join(f'{digest}  {name}\n' for name, digest in sorted(entries.items()))


def git(*args):
    # Ignore ambient Git directory/index overrides when identifying the build tree.
    env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    return subprocess.check_output(['git', *args], cwd=ROOT, env=env, text=True).strip()


def clean_source():
    require(Path(git('rev-parse', '--show-toplevel')) == ROOT, 'build source must be a Git checkout')
    require(not git('status', '--porcelain=v1', '--untracked-files=all'),
            'release builds require a clean checkout (including untracked files)')
    return git('rev-parse', '--verify', 'HEAD')


def release_plan(version):
    require(re.fullmatch(r'(?:0|[1-9]\d?)(?:\.(?:0|[1-9]\d?)){1,2}', version, re.ASCII),
            'version must be bare MAJOR.MINOR or MAJOR.MINOR.PATCH with each component 0–99')
    parts = version.split('.')
    internal = '.'.join(parts + ['0'] if len(parts) == 2 else parts)
    jobs = yaml.safe_load((ROOT / MATRIX).read_text())['jobs']
    profiles = []
    usb_versions = set()
    for job in ('build', 'build-qube'):
        qube = job == 'build-qube'
        rows = jobs[job]['strategy']['matrix']['include']
        require(len(rows) == 7, f'{job}: expected seven official profiles')
        for row in rows:
            name = row['output_name']
            keyboard = row['keyboard']
            board = ROOT / 'keyboards' / keyboard
            config = board / row['keyboard_toml']
            descriptor = board / row['vial_json']
            identity = json.loads(descriptor.read_text())
            require(identity['firmware']['name'] == 'RMK'
                    and identity['firmware']['version'] == identity['firmwareVersion'] == version,
                    f'{descriptor.name} ({name}): source firmware version does not match {version}')
            build_rs = (board / 'build.rs').read_text()
            if keyboard == 'classic_qube':
                choices = re.findall(r'\("([\d.]+)",\s*"(0x[0-9]{4})"\)', build_rs)
                require(len(choices) == 2 and all(value == internal for value, _ in choices),
                        f'{name}: inconsistent build.rs version/BCD')
                usb_versions.update(bcd for _, bcd in choices)
            else:
                stem = ('QUBE_' if qube else 'STANDALONE_') if keyboard == 'k04' else ''
                require(f'const {stem}FIRMWARE_VERSION: &str = "{internal}";' in build_rs,
                        f'{name}: inconsistent build.rs firmware version')
                bcd = re.search(rf'\bconst {stem}FIRMWARE_VERSION_BCD: &str = "(0x[0-9]{{4}})";', build_rs)
                if not bcd:
                    raise ValueError(f'{name}: invalid build.rs version/BCD')
                usb_versions.add(bcd[1])
                if stem:
                    require(f'const {stem}RELEASE_VERSION: &str = "{version}";' in build_rs,
                            f'{name}: inconsistent build.rs release version')
            settings = tomllib.loads(config.read_text())
            target = tomllib.loads((board / '.cargo/config.toml').read_text())['build']['target']
            require(target == row.get('target', TARGET) == TARGET,
                    f'{name}: unsupported target in release matrix')
            roles = []
            for binary in (('qube', 'left', 'right') if qube else ('central', 'peripheral')):
                if binary == 'qube':
                    flags = '--no-default-features ' + row['qube_features']
                    filename, base = f'{name}_dongle.uf2', 0x1000
                elif qube:
                    flags = row.get('half_no_default', '') + ' ' + row['half_features']
                    filename, base = f'{name}_{binary}.uf2', 0x26000
                else:
                    flags = row['build_features']
                    side = 'left' if binary == 'central' else 'right'
                    filename = row.get(f'{binary}_output_name', f'{name}_{side}.uf2')
                    base = int(str(row.get('uf2_base', '0x26000')), 0)
                family = int(str(row.get('uf2_family', FAMILY)), 0)
                require(family == FAMILY, f'{name}: unsupported UF2 family')
                memory = ('memory_qube.x' if binary == 'qube' else 'memory_halves.x') \
                    if keyboard in ('classic_qube', 'k04') else 'memory.x'
                geometry = re.search(r'FLASH\s*:\s*ORIGIN\s*=\s*(0x[\da-fA-F]+),\s*LENGTH\s*=\s*(\d+)K',
                                     (board / memory).read_text())
                if not geometry or int(geometry[1], 16) != base:
                    raise ValueError(f'{name}/{binary}: mismatched flash origin')
                limit = min(base + 1024 * int(geometry[2]), settings['storage']['start_addr'])
                require(limit > base and re.fullmatch(r'[A-Za-z0-9_-]+\.uf2', filename),
                        f'{name}/{binary}: invalid flash limit or UF2 filename')
                roles.append({'bin': binary, 'flags': shlex.split(flags), 'file': filename,
                              'base': base, 'family': family, 'limit': limit})
            require(re.fullmatch(r'[a-z0-9_]+', name), f'invalid profile name: {name}')
            slug = K04_ASSET.get(name, name.replace('_', '-'))
            profiles.append({'name': name, 'target': target, 'archive': f'{slug}-v{version}.zip',
                             'board': str(board.relative_to(ROOT)), 'toml': config.name,
                             'descriptor': descriptor.name, 'roles': roles})
    require(len(usb_versions) == 1, 'source USB BCD version differs across profiles')
    if parts[0] == '0':
        require(usb_versions == {'0x' + ''.join(part.zfill(2) for part in internal.split('.')[1:])},
                'source USB BCD does not match the 0.x firmware version')
    require(len({row['archive'] for row in profiles}) == 14
            and len({row['name'] for row in profiles}) == 14
            and len({role['file'] for row in profiles for role in row['roles']}) == 35,
            'official inventory must contain 14 distinct profiles and 35 distinct UF2s')
    return profiles


def verify_uf2(image, raw, role):
    require(len(raw) >= 8, f"{role['file']}: empty or truncated binary")
    stack, reset = struct.unpack_from('<2I', raw)
    require(0x20000000 < stack <= 0x20040000 and stack % 4 == 0
            and reset & 1 and role['base'] <= (reset & ~1) < role['base'] + len(raw),
            f"{role['file']}: invalid nRF52840 vectors")
    padded = raw + bytes(-len(raw) % 256)
    blocks = len(padded) // 256
    require(role['base'] + len(padded) <= role['limit'], f"{role['file']}: exceeds flash/storage boundary")
    require(len(image) == 512 * blocks, f"{role['file']}: wrong UF2 block count")
    for i in range(blocks):
        block = image[i * 512:(i + 1) * 512]
        expected = (0x0A324655, 0x9E5D5157, 0x2000, role['base'] + 256 * i,
                    256, i, blocks, role['family'])
        require(struct.unpack_from('<8I', block) == expected and block[-4:] == b'0\x6f\xb1\x0a'
                and block[32:288] == padded[i * 256:(i + 1) * 256] and not any(block[288:-4]),
                f"{role['file']}: invalid UF2 header, address or payload at block {i}")


def checkpoint_inputs(profile):
    board = ROOT / profile['board']
    # Rustup picks the effective toolchain relative to the board, not the repo root.
    def report(*command):
        return subprocess.check_output(command, cwd=board, text=True).strip()

    sysroot = Path(report('rustc', '--print', 'sysroot'))
    tools = ('cargo', 'rustc', str(sysroot / 'bin/rustc'), str(sysroot / 'bin/cargo'),
             'flip-link', 'arm-none-eabi-gcc', 'arm-none-eabi-objdump', 'arm-none-eabi-objcopy',
             'clang', 'cc', 'ld', 'ar', 'pkg-config', sys.executable)
    config_dirs = {path / '.cargo' for path in (board, *board.parents)}
    config_dirs.add(Path(os.environ.get('CARGO_HOME', Path.home() / '.cargo')).expanduser())
    config = {str(path): sha(path.read_bytes()) for directory in config_dirs
              for name in ('config', 'config.toml') if (path := directory / name).is_file()}
    prefixes = ('CARGO_', 'RUST', 'CC_', 'CXX_', 'AR_', 'CFLAGS_', 'CXXFLAGS_', 'CPATH',
                'LIBCLANG_', 'CLANG_', 'BINDGEN_', 'PKG_CONFIG', 'ARM_', 'CROSS_', 'DEFMT_', 'LD_')
    exact = {'HOME', 'PATH', 'CC', 'CXX', 'AR', 'CFLAGS', 'CXXFLAGS', 'CPPFLAGS', 'LDFLAGS',
             'C_INCLUDE_PATH', 'CPLUS_INCLUDE_PATH', 'LIBRARY_PATH', 'SOURCE_DATE_EPOCH'}
    config_env = {key: value for key, value in os.environ.items()
                  if (key in exact or key.startswith(prefixes)) and key != 'CARGO_TARGET_DIR'}
    wrappers = [config_env[key] for key in ('RUSTC', 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER')
                if config_env.get(key)]
    return {'tools': tools_identity((*tools, *wrappers), board), 'rust': report('rustc', '-vV'),
            'cargo': report('cargo', '-V'), 'configs': config, 'environment': fingerprint(config_env)}


def build_role(profile, role, converter, targets, staging, offline):
    board = ROOT / profile['board']
    env = {**os.environ, 'KEYBOARD_TOML_PATH': str(board / profile['toml']),
           'VIAL_JSON_PATH': str(board / profile['descriptor']), 'RUST_MIN_STACK': '33554432'}
    binary = role['bin']
    # Match the hosted separation between the Qube dongle and its halves.
    cache = targets / ('qube' if binary == 'qube' else 'halves')
    command = ['cargo', 'build', '--locked', '--release', '--target', profile['target'], '--bin', binary]
    if offline:
        command.append('--offline')
    subprocess.run(command + role['flags'], cwd=board, env={**env, 'CARGO_TARGET_DIR': str(cache)}, check=True)
    elf = cache / profile['target'] / 'release' / binary
    headers = subprocess.check_output(['arm-none-eabi-objdump', '-h', elf], text=True)
    vectors = re.search(r'^\s*\d+\s+\.vector_table\s+[\da-fA-F]+\s+([\da-fA-F]+)\s+([\da-fA-F]+)',
                        headers, re.MULTILINE)
    require(vectors and all(int(address, 16) == role['base'] for address in vectors.groups()),
            f'{elf}: .vector_table is not linked at the expected UF2 address')
    raw_file = staging / f'{binary}.bin'
    raw_file.unlink(missing_ok=True)
    subprocess.run(['arm-none-eabi-objcopy', '-O', 'binary', elf, raw_file], check=True)
    image_file = staging / role['file']
    # --convert is essential: the upstream tool otherwise looks for a mounted bootloader.
    subprocess.run([sys.executable, converter, '--convert', '--base', hex(role['base']),
                    '--family', hex(role['family']), '--output', image_file, raw_file], check=True)
    return image_file.read_bytes(), raw_file.read_bytes()


def build_profile(profile, converter, targets, staging, offline, *, checkpoints=None, check_inputs=None):
    files = {}
    for role in profile['roles']:
        name = role['file']
        resumed = checkpoints.load(name) if checkpoints else None
        if resumed is not None:
            image, raw = resumed
            verify_uf2(image, raw, role)
            print(f'Reusing {name}', flush=True)
        else:
            image, raw = build_role(profile, role, converter, targets, staging, offline)
            verify_uf2(image, raw, role)
            if checkpoints:
                if check_inputs is None:
                    raise ValueError('Checkpointing requires a source and converter check')
                check_inputs()
                checkpoints.save(name, image, raw)
        files[name] = image
    return files


def package_profile(path, profile, files, commit):
    require(set(files) == {role['file'] for role in profile['roles']}, f'{path.name}: incomplete UF2 inventory')
    sums = {name: sha(data) for name, data in files.items()}
    members = {**files, 'BUILD_COMMIT.txt': (commit + '\n').encode(),
               'SHA256SUMS.txt': checksum_file(sums).encode()}
    with ZipFile(path, 'x') as archive:
        for name, data in sorted(members.items()):
            entry = ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            archive.writestr(entry, data, compress_type=ZIP_DEFLATED)
    with ZipFile(path) as archive:
        require(archive.testzip() is None and sorted(archive.namelist()) == sorted(members)
                and all(archive.read(name) == data for name, data in members.items()),
                f'{path.name}: ZIP read-back did not match packaged bytes')
    return {'archive': path.name, 'sha256': sha(path.read_bytes()), 'uf2_sha256': sums,
            **{key: profile[key] for key in ('name', 'board', 'toml', 'descriptor', 'target', 'roles')}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--version', required=True, help='public source version, without v prefix')
    parser.add_argument('--plan', action='store_true', help='show the exact inputs and filenames without building')
    parser.add_argument('--profile', help='build one named matrix profile only (not a complete release)')
    parser.add_argument('--offline', action='store_true', help='pass --offline to Cargo')
    parser.add_argument('--uf2conv', type=Path, help='local Microsoft uf2conv.py, beside uf2families.json')
    parser.add_argument('--output', type=Path, help='new output directory outside the source checkout')
    parser.add_argument('--target-dir', type=Path, default=os.getenv('CARGO_TARGET_DIR'),
                        help='Cargo cache outside the source checkout (default: CARGO_TARGET_DIR)')
    parser.add_argument('--checkpoint-dir', type=Path, help='reuse verified firmware roles in this separate directory')
    args = parser.parse_args()
    try:
        commit = None if args.plan else clean_source()
        profiles = release_plan(args.version)
        if args.profile:
            profiles = [profile for profile in profiles if profile['name'] == args.profile]
            require(profiles, f'unknown release profile: {args.profile}')
        if args.plan:
            print(json.dumps(profiles, indent=2))
            return
        require(args.output and args.uf2conv and args.target_dir,
                'build requires --output, --uf2conv and --target-dir (or CARGO_TARGET_DIR)')
        output = args.output.resolve()
        targets = args.target_dir.resolve() / 'ergohaven-firmware-release'
        require(not output.exists() and not args.output.is_symlink() and output.parent.is_dir(),
                'output must be a new directory in an existing parent')
        require(not output.is_relative_to(ROOT) and not targets.is_relative_to(ROOT)
                and not targets.is_relative_to(output), 'output and build cache must be separate and outside the checkout')
        converter = args.uf2conv.resolve(strict=True)
        converter_hashes = {path.name: sha(path.read_bytes())
                            for path in (converter, converter.with_name('uf2families.json'))}
        checkpoint_base = (checkpoint_root(args.checkpoint_dir, ROOT, output)
                           if args.checkpoint_dir is not None else None)

        def verify_inputs_unchanged():
            require(clean_source() == commit, 'source revision changed while building')
            require(all(sha(converter.with_name(name).read_bytes()) == digest
                        for name, digest in converter_hashes.items()), 'UF2 converter changed while building')

        with tempfile.TemporaryDirectory(prefix='.firmware-', dir=output.parent) as temp:
            work = Path(temp)
            assets = work / 'assets'
            assets.mkdir()
            packages = []
            for profile in profiles:
                options = {}
                if checkpoint_base is not None:
                    checkpoints = Checkpoints(checkpoint_base, {
                        'kind': 'rmk', 'commit': commit, 'source_root': str(ROOT), 'profile': profile,
                        'tools': checkpoint_inputs(profile), 'converter': converter_hashes,
                    })
                    options = {'checkpoints': checkpoints, 'check_inputs': verify_inputs_unchanged}
                # Reuse objects between roles of this profile, not between different board inputs.
                # Verified checkpoints outlive this temporary Cargo tree, including on failure.
                targets.mkdir(parents=True, exist_ok=True)
                with tempfile.TemporaryDirectory(prefix=f"{profile['name']}-", dir=targets) as cache:
                    files = build_profile(profile, converter, Path(cache), work, args.offline, **options)
                packages.append(package_profile(assets / profile['archive'], profile, files, commit))
            verify_inputs_unchanged()
            (assets / 'manifest.json').write_text(json.dumps({
                'schema': 1, 'source_sha': commit, 'tag': f'v{args.version}',
                'complete': args.profile is None, 'uf2_converter_sha256': converter_hashes,
                'profile_packages': packages,
            }, indent=2) + '\n')
            lines = ['# Ergohaven RMK firmware', '', f'Source: `{commit}`. Version: `{args.version}`.', '',
                     'Choose one matching standalone pair or Qube triple. Never mix profiles.',
                     'Velvet standalone: right is main, left is peripheral.',
                     'Back up your layout and settings before updating. No reset or migration utility is included.',
                     '', '| Archive | UF2 images |', '|---|---|']
            for package in packages:
                images = ', '.join(f"`{role['file']}` ({role['bin']})" for role in package['roles'])
                lines.append(f"| `{package['archive']}` | {images} |")
            (assets / 'README.md').write_text('\n'.join(lines) + '\n')
            (assets / 'SHA256SUMS.txt').write_text(checksum_file({
                path.name: sha(path.read_bytes()) for path in assets.iterdir()
            }))
            require(not output.exists() and not output.is_symlink(), 'output appeared while building')
            assets.rename(output)
        print(f'{len(packages)} ZIP(s), {sum(len(row["roles"]) for row in packages)} UF2(s): {output}')
    except (OSError, ValueError, KeyError, TypeError, yaml.YAMLError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'firmware release: {error}\n')


if __name__ == '__main__':
    main()
