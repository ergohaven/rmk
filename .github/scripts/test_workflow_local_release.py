"""Local firmware release and the repository's event boundary."""
import hashlib
import importlib
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile

import yaml

ROOT = Path(__file__).resolve().parents[2]
RELEASE = ROOT / 'scripts/release_firmware.py'
sys.path.insert(0, str(RELEASE.parent))
release = importlib.import_module('release_firmware')
sys.path.pop(0)

EXPECTED_ASSETS = {
    'imperial44', 'imperial44-qube', 'k03', 'k03-qube', 'k04', 'k04-qube',
    'k04-mini', 'k04-mini-qube', 'k04-micro', 'k04-micro-qube', 'op36',
    'op36-qube', 'velvet', 'velvet-qube',
}


def images(role):
    raw = struct.pack('<2I', 0x2003FFF8, role['base'] + 9) + b'\xf1' * 252
    blocks = []
    for i in range(2):
        header = struct.pack('<8I', 0xA324655, 0x9E5D5157, 0x2000, role['base'] + 256 * i,
                             256, i, 2, role['family'])
        blocks.append(header + raw[256 * i:256 * (i + 1)].ljust(476, b'\0') + struct.pack('<I', 0xAB16F30))
    return b''.join(blocks), raw


class LocalReleaseTests(unittest.TestCase):
    def test_only_explicit_entries_and_release_notification_remain(self):
        expected = {
            'build.yml': {'workflow_call'}, 'ci.yml': {'workflow_call'},
            'user_build.yml': {'workflow_call'}, 'publish.yml': {'workflow_dispatch'},
            'release-pr.yml': {'workflow_dispatch'}, 'dc.yml': {'release'},
        }
        actual = {}
        for path in (ROOT / '.github/workflows').iterdir():
            if path.suffix not in ('.yml', '.yaml'):
                continue
            workflow = yaml.safe_load(path.read_text())
            events = workflow.get('on', workflow.get(True))
            actual[path.name] = {events} if isinstance(events, str) else set(events)
        self.assertEqual(actual, expected)

    def test_local_plan_is_the_full_public_inventory(self):
        result = subprocess.run([sys.executable, RELEASE, '--plan', '--version', '0.5'],
                                cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        profiles = json.loads(result.stdout)
        self.assertEqual({row['archive'] for row in profiles},
                         {f'{asset}-v0.5.zip' for asset in EXPECTED_ASSETS})
        self.assertEqual(len(profiles), 14)
        self.assertEqual(sum(len(row['roles']) for row in profiles), 35)
        velvet = next(row for row in profiles if row['archive'] == 'velvet-v0.5.zip')
        self.assertEqual({role['bin']: role['file'] for role in velvet['roles']}, {
            'central': 'velvet_standalone_right_main.uf2',
            'peripheral': 'velvet_standalone_left_peripheral.uf2',
        })
        mini = next(row for row in profiles if row['name'] == 'k04_qube_mini')
        self.assertEqual((mini['toml'], mini['descriptor']),
                         ('keyboard_qube_mini.toml', 'vial_qube_mini_universal.json'))
        self.assertEqual({role['bin']: role['flags'] for role in mini['roles']}, {
            'qube': ['--no-default-features', '--features', 'qube,universal_mac_iso'],
            'left': ['--no-default-features', '--features', 'qube-half,universal_mac_iso'],
            'right': ['--no-default-features', '--features', 'qube-half,universal_mac_iso'],
        })
        for profile in profiles:
            qube = profile['archive'].endswith('-qube-v0.5.zip')
            self.assertEqual({role['bin'] for role in profile['roles']},
                             {'qube', 'left', 'right'} if qube else {'central', 'peripheral'})
            for role in profile['roles']:
                self.assertEqual(role['base'], 0x1000 if role['bin'] == 'qube' else 0x26000)
                self.assertEqual(role['limit'], 0xCC000)
                self.assertEqual(role['family'], 0xADA52840)
        for version in ('0.5.0', '0.4', 'v0.5'):
            rejected = subprocess.run([sys.executable, RELEASE, '--plan', '--version', version],
                                      cwd=ROOT, capture_output=True, text=True)
            self.assertNotEqual(rejected.returncode, 0, version)
            self.assertIn('version', rejected.stderr)

    def test_uf2_rejects_bad_payload_address_and_storage_overlap(self):
        role = release.release_plan('0.5')[0]['roles'][0]
        image, raw = images(role)
        release.verify_uf2(image, raw, role)
        for offset in (12, 72, 32 + 256, 512 + 32 + 4, 1023):
            broken = bytearray(image)
            broken[offset] ^= 1
            with self.subTest(offset=offset), self.assertRaisesRegex(ValueError, 'invalid UF2'):
                release.verify_uf2(broken, raw, role)
        with self.assertRaisesRegex(ValueError, 'storage boundary'):
            release.verify_uf2(image, raw, {**role, 'limit': role['base'] + 256})

    def test_local_release_packages_exact_members_and_checksums(self):
        commit = 'a' * 40

        target_dirs = []

        def fake_build(profile, _converter, targets, *_args):
            self.assertTrue(targets.is_dir())
            self.assertTrue(all(not path.exists() for path in target_dirs),
                            'completed profiles must not occupy build cache')
            target_dirs.append(targets)
            (targets / 'intermediate.o').touch()
            files = {}
            for role in profile['roles']:
                image, raw = images(role)
                release.verify_uf2(image, raw, role)
                files[role['file']] = image
            return files

        with tempfile.TemporaryDirectory() as tmp:
            temp = Path(tmp)
            converter = temp / 'uf2conv.py'
            converter.touch()
            (temp / 'uf2families.json').touch()
            output = temp / 'release'
            old = temp / 'cache/ergohaven-firmware-release/old-profile/old.o'
            old.parent.mkdir(parents=True)
            old.write_bytes(b'old cache is outside this run')
            argv = [str(RELEASE), '--version', '0.5', '--uf2conv', str(converter),
                    '--target-dir', str(temp / 'cache'), '--output', str(output)]
            with patch.object(sys, 'argv', argv), patch.object(release, 'clean_source', return_value=commit), \
                    patch.object(release, 'build_profile', side_effect=fake_build) as builder:
                release.main()
                self.assertEqual(builder.call_count, 14)
                with self.assertRaises(SystemExit) as exc:
                    release.main()
                self.assertEqual(exc.exception.code, 1)
                self.assertEqual(builder.call_count, 14, 'existing output must be refused before building')
            self.assertTrue(all(not path.exists() for path in target_dirs))
            self.assertEqual(old.read_bytes(), b'old cache is outside this run')
            manifest = json.loads((output / 'manifest.json').read_text())
            self.assertTrue(manifest['complete'])
            self.assertEqual(manifest['source_sha'], commit)
            self.assertEqual(manifest['tag'], 'v0.5')
            packages = manifest['profile_packages']
            self.assertEqual({p['archive'] for p in packages}, {f'{slug}-v0.5.zip' for slug in EXPECTED_ASSETS})
            self.assertEqual(sum(len(p['uf2_sha256']) for p in packages), 35)
            for package in packages:
                checksums = package['uf2_sha256']
                with ZipFile(output / package['archive']) as archive:
                    self.assertIsNone(archive.testzip())
                    self.assertCountEqual(archive.namelist(), [*checksums, 'BUILD_COMMIT.txt', 'SHA256SUMS.txt'])
                    self.assertEqual(archive.read('BUILD_COMMIT.txt'), (commit + '\n').encode())
                    self.assertEqual(archive.read('SHA256SUMS.txt'), release.checksum_file(checksums).encode())
                    for filename, digest in checksums.items():
                        self.assertEqual(hashlib.sha256(archive.read(filename)).hexdigest(), digest)
            expected = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                        for p in output.iterdir() if p.name != 'SHA256SUMS.txt'}
            self.assertEqual((output / 'SHA256SUMS.txt').read_text(), release.checksum_file(expected))

    def test_checkpoint_resumes_interrupted_qube_and_reuses_all_roles(self):
        commit = ['a' * 40]
        attempts = []
        profile = next(p for p in release.release_plan('0.5') if p['name'] == 'k04_qube_mini')

        def fake_build_role(profile, role, converter, targets, *_args):
            attempts.append(role['bin'])
            (targets / 'intermediate.o').touch()
            if len(attempts) == 2:
                raise subprocess.CalledProcessError(2, ['cargo'])
            return images(role)

        with tempfile.TemporaryDirectory() as tmp:
            temp = Path(tmp)
            converter = temp / 'uf2conv.py'
            converter.touch()
            (temp / 'uf2families.json').touch()
            output, checkpoints = temp / 'release', temp / 'checkpoints'
            argv = [str(RELEASE), '--version', '0.5', '--profile', profile['name'],
                    '--uf2conv', str(converter), '--target-dir', str(temp / 'cache'),
                    '--checkpoint-dir', str(checkpoints), '--output', str(output)]
            with patch.object(sys, 'argv', argv), \
                    patch.object(release, 'clean_source', side_effect=lambda: commit[0]), \
                    patch.object(release, 'checkpoint_inputs', return_value={'tool': 'A'}, create=True), \
                    patch.object(release, 'build_role', side_effect=fake_build_role, create=True):
                with self.assertRaises(SystemExit) as exc:
                    release.main()
                self.assertEqual(exc.exception.code, 1)
                self.assertEqual(attempts, ['qube', 'left'])
                self.assertFalse(output.exists())
                self.assertEqual(list((temp / 'cache/ergohaven-firmware-release').iterdir()), [])
                release.main()
                self.assertEqual(attempts, ['qube', 'left', 'left', 'right'])
                argv[-1] = str(temp / 'copy')
                release.main()
                self.assertEqual(len(attempts), 4)
                self.assertEqual((output / profile['archive']).read_bytes(),
                                 (temp / 'copy' / profile['archive']).read_bytes())

                right = profile['roles'][2]['file']
                entry, = checkpoints.rglob(right + '.checkpoint')
                payload = entry.read_bytes()
                entry.write_bytes(payload[:-1] + bytes([payload[-1] ^ 1]))
                argv[-1] = str(temp / 'repair')
                release.main()
                self.assertEqual(attempts[4:], ['right'])

                argv[-1] = str(temp / 'retry-package')
                with patch.object(release, 'package_profile', side_effect=OSError('packaging failed')):
                    with self.assertRaises(SystemExit) as exc:
                        release.main()
                    self.assertEqual(exc.exception.code, 1)
                self.assertFalse(Path(argv[-1]).exists())
                release.main()
                self.assertEqual(len(attempts), 5)

                converter.write_text('# changed converter\n')
                argv[-1] = str(temp / 'changed')
                release.main()
                self.assertEqual(attempts[5:], ['qube', 'left', 'right'])

                commit[0] = 'b' * 40
                argv[-1] = str(temp / 'new-source')
                release.main()
                self.assertEqual(attempts[8:], ['qube', 'left', 'right'])

    def test_clean_source_rejects_real_dirty_git_checkout_before_build(self):
        # A standalone repository with an untracked input is dirty even before its first commit.
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve()
            subprocess.run(['git', 'init', '-q', path], check=True)
            (path / 'untracked').touch()
            with patch.object(release, 'ROOT', path), self.assertRaisesRegex(ValueError, 'clean checkout'):
                release.clean_source()


if __name__ == '__main__':
    unittest.main()
