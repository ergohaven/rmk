"""Exercise the real Velvet and Qube descriptor generators with host build dependencies."""
import hashlib
import json
import lzma
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EVIDENCE = Path(os.environ['VELVET_EVIDENCE'])
BASE = 'c92ec2beb9807fe447f1eda12ebb572b1aac279b'
DURATIONS = [250, 500, 750, 1000, 1250, 1500, 50, 100, 150, 200, 300, 350, 400, 450, 1750, 2000, 2250, 2500, 2750, 3000]


def bind(data, name):
    digest = hashlib.sha256(data).hexdigest()
    dest = EVIDENCE / 'sources' / digest
    dest.parent.mkdir(exist_ok=True)
    if not dest.exists():
        dest.write_bytes(data)
    print(digest, name, flush=True)
    return data


def main():
    cache = Path(os.environ['AGENT_BUILD_CACHE']) / 'velvet-descriptor-probe'
    (cache / 'common').mkdir(parents=True, exist_ok=True)
    (cache / 'src').mkdir(exist_ok=True)
    for name in ['velvet_auto_layer_descriptor.rs', 'velvet_auto_layer_timeouts.in']:
        src = ROOT / 'keyboards/common' / name
        if src.exists():
            (cache / 'common' / name).write_bytes(bind(src.read_bytes(), str(src.relative_to(ROOT))))
    bind(Path(__file__).read_bytes(), str(Path(__file__).relative_to(ROOT)))
    bind((ROOT / 'keyboards/velvet/Cargo.lock').read_bytes(), 'keyboards/velvet/Cargo.lock')
    versions = {p['name']: p['version'] for p in tomllib.loads((ROOT / 'keyboards/velvet/Cargo.lock').read_text())['package']}
    deps = '\n'.join(f'{name} = "={versions[name]}"' for name in ['xz2', 'json', 'const-gen'])
    (cache / 'Cargo.toml').write_text('[package]\nname="velvet-descriptor-probe"\nversion="0.0.0"\nedition="2024"\n[dependencies]\n' + deps + '\n[workspace]\n')
    for board, qube in [('classic_qube', True), ('velvet', False)]:
        rel = f'keyboards/{board}/build.rs'
        sources = [('candidate', (ROOT / rel).read_bytes())]
        if qube:
            sources.insert(0, ('baseline', subprocess.check_output(['git', 'show', f'{BASE}:{rel}'], cwd=ROOT)))
        baseline = None
        for variant, data in sources:
            script = bind(data, f'{variant}:{rel}').decode()
            body = script.split('fn generate_vial_config', 1)[1]
            if qube:
                body = body.split('fn generate_qube_profile', 1)[0]
            extra = '\n'.join(line for line in script.splitlines() if line == '#[path = "../common/velvet_auto_layer_descriptor.rs"]')
            if extra:
                extra += '\nmod velvet_auto_layer_descriptor;\n'
            headers = 'use const_gen::*; use std::fs::File; use std::io::Read; use std::path::{Path,PathBuf}; use std::{env,fs}; use xz2::read::XzEncoder;\n'
            call = 'generate_vial_config(Path::new(&env::var("VIAL_JSON_PATH").unwrap()));' if qube else 'generate_vial_config();'
            (cache / 'src/main.rs').write_text(headers + extra + f'fn main() {{ {call} }}\nfn generate_vial_config' + body)
            descriptions = ['vial_velvet_universal.json'] if qube else ['vial.json', 'vial_universal.json']
            for name in descriptions:
                definition = ROOT / 'keyboards' / board / name
                bind(definition.read_bytes(), str(definition.relative_to(ROOT)))
                env = os.environ | {'VIAL_JSON_PATH': str(definition), 'OUT_DIR': str(cache)}
                if 'universal' in name:
                    env['CARGO_FEATURE_UNIVERSAL_MAC_ISO'] = '1'
                if qube:
                    env['CARGO_FEATURE_QUBE'] = '1'
                # Invoke outside the board's Cargo target config and explicitly use host Cargo.
                subprocess.run(['cargo', 'run', '--offline', '--quiet', '--target', 'x86_64-unknown-linux-gnu'], cwd=cache, env=env, check=True)
                const = (cache / 'config_generated.rs').read_text().split('pub const VIAL_KEYBOARD_DEF', 1)[1].split('=', 1)[1].split(';', 1)[0]
                packed = bytes(map(int, re.findall(r'(\d+)u8', const)))
                decoded = lzma.decompress(packed)
                (EVIDENCE / f'{sys.argv[1]}-{board}-{variant}-{name}').write_bytes(decoded)
                actual = json.loads(decoded)
                if variant == 'baseline':
                    baseline = decoded
                elif qube:
                    assert decoded == baseline, 'Qube descriptor changed'
                else:
                    original = json.loads(definition.read_text())
                    auto = next(g['fields'] for g in actual['settings'] if g['name'] == 'Auto layer')
                    by_id = {f['qsid']: f for g in actual['settings'] for f in g['fields']}
                    assert len(by_id) == sum(len(g['fields']) for g in actual['settings']), 'duplicate QSID'
                    assert 339 in by_id, f'{name} missing threshold'
                    assert by_id[339] == {'type':'integer', 'title':'Auto layer threshold', 'qsid':339, 'width':1, 'min':0, 'max':100}
                    assert by_id[335] == {'type':'boolean', 'title':'Auto layer deactivate on key', 'qsid':335, 'bit':0}
                    assert by_id[324]['variants'] == [f'{ms} ms' for ms in DURATIONS]
                    old_auto = next(g['fields'] for g in original['settings'] if g['name'] == 'Auto layer')
                    for field in [by_id[339], by_id[335]]:
                        auto.remove(field)
                    by_id[324]['variants'] = next(f['variants'] for f in old_auto if f['qsid'] == 324)
                    assert actual == original, 'unrelated descriptor delta'
    print('PASS: standalone descriptors match the settings contract; Qube is byte-identical to base')


if __name__ == '__main__':
    main()
