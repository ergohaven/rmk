"""Preserve the full job payloads behind explicit crate qualification."""
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
RELEASE = '${{ inputs.full-validation == true }}'


def workflow(name):
    return yaml.safe_load((ROOT / '.github/workflows' / name).read_text())


class SimpleBuildTests(unittest.TestCase):
    def test_phenom_pause_removes_only_the_three_official_rows(self):
        fixture = json.loads((ROOT / '.github/scripts/fixtures/paused_phenom_profiles.json').read_text())
        self.assertEqual(fixture['source_commit'], 'b73b77dd13eabde5c3aa202a8d386b8404f4dab0')
        original = yaml.safe_load(subprocess.check_output(
            ['git', 'show', fixture['source_commit'] + ':.github/workflows/build.yml'],
            cwd=ROOT, text=True))
        old_rows = original['jobs']['build']['strategy']['matrix']['include']
        self.assertEqual(fixture['rows'], [row for row in old_rows if row['keyboard'] == 'phenom'])
        current = workflow('build.yml')
        self.assertEqual(current['jobs']['build']['strategy']['matrix']['include'],
                         [row for row in old_rows if row['keyboard'] != 'phenom'])
        restored = copy.deepcopy(current)
        restored['jobs']['build']['strategy']['matrix']['include'].extend(fixture['rows'])
        # Reverse only the entrypoint and job gates that changed for local release.
        restored[True] = original[True]
        restored['jobs']['plan']['if'] = original['jobs']['plan']['if']
        restored['jobs']['plan']['steps'][-1]['env'] = original['jobs']['plan']['steps'][-1]['env']
        for owner in ('build', 'build-qube'):
            self.assertEqual(restored['jobs'][owner].pop('needs'), ['plan'])
            restored['jobs'][owner]['if'] = original['jobs'][owner]['if']
        restored['jobs']['complete']['if'] = original['jobs']['complete']['if']
        self.assertEqual(restored, original)
        for row in fixture['rows']:
            self.assertTrue((ROOT / 'keyboards' / row['keyboard'] / row['keyboard_toml']).is_file())
            self.assertTrue((ROOT / 'keyboards' / row['keyboard'] / row['vial_json']).is_file())

    def test_reusable_firmware_build_keeps_secrets_out_of_compile_jobs(self):
        jobs = workflow('build.yml')['jobs']
        self.assertNotIn('if', jobs['plan'])
        for owner in ('build', 'build-qube'):
            job = jobs[owner]
            self.assertNotIn('container', job)
            for step in job['steps']:
                self.assertFalse(any(command in step.get('run', '') for command in
                                     ('cargo test', 'nextest', 'ci_policy.py', 'docker ', 'nix ')))
                self.assertNotIn('secrets.', json.dumps(step))
        for owner in ('validate-profile', 'build-settings-reset'):
            self.assertEqual(jobs[owner]['if'], "needs.plan.outputs.run == 'true'")
            self.assertEqual(jobs[owner]['needs'], ['plan'])

    def test_reusable_release_validation_is_selected_by_explicit_input(self):
        for name in ('build.yml', 'ci.yml'):
            data = workflow(name)
            events = data.get('on', data.get(True))
            self.assertEqual(set(events), {'workflow_call'})
            self.assertEqual(events['workflow_call']['inputs']['full-validation']['default'], True)
            self.assertEqual(data['jobs']['plan']['steps'][-1]['env'], {'FULL_VALIDATION': RELEASE})
            self.assertEqual(data['permissions'], {'contents': 'read'})

    def test_real_release_selector_writes_both_boolean_values_without_network(self):
        for name in ('build.yml', 'ci.yml'):
            body = workflow(name)['jobs']['plan']['steps'][-1]['run']
            with tempfile.TemporaryDirectory() as tmp:
                for value in ('true', 'false'):
                    target = Path(tmp) / value
                    result = subprocess.run(['bash', '-euo', 'pipefail', '-c', body],
                                            env={**os.environ, 'FULL_VALIDATION': value,
                                                 'GITHUB_OUTPUT': str(target)}, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(target.read_text(), f'run={value}\n')

    def test_reusable_owners_cannot_cancel_each_other_in_the_publish_caller(self):
        groups = [workflow(name)['concurrency']['group'] for name in ('build.yml', 'ci.yml')]
        self.assertNotEqual(*groups)
        self.assertTrue(all('github.workflow' not in group and 'github.event_name' in group for group in groups))

    def test_publication_waits_for_complete_tests_and_firmware_without_new_secrets(self):
        current = workflow('publish.yml')
        original = yaml.safe_load(subprocess.check_output(
            ['git', 'show', '41e39aefcf11fd954ef7a3ccbf3a7ac07cec835c:.github/workflows/publish.yml'],
            cwd=ROOT, text=True))
        jobs = current['jobs']
        self.assertEqual(jobs['publish']['needs'], ['plan', 'validate-release', 'validate-firmware'])
        for name, path in (('validate-release', 'ci.yml'), ('validate-firmware', 'build.yml')):
            job = jobs[name]
            self.assertEqual(job['uses'], './.github/workflows/' + path)
            self.assertEqual(job['needs'], 'plan')
            self.assertEqual(job['if'], "needs.plan.outputs.release == 'true'")
            self.assertEqual(job['with'], {'full-validation': True})
            self.assertNotIn('secrets', job)
        restored = copy.deepcopy(current)
        restored['jobs'].pop('validate-release')
        restored['jobs'].pop('validate-firmware')
        restored['jobs']['publish']['needs'] = 'plan'
        self.assertEqual(current[True], {'workflow_dispatch': None})
        self.assertEqual(jobs['plan']['if'], "github.actor == 'HaoboGu' && github.ref == 'refs/heads/main'")
        self.assertEqual(jobs['plan']['permissions'], {'contents': 'read'})
        gate = jobs['plan']['steps'][1]
        self.assertEqual(gate['run'], '''echo 'release=true' >> "$GITHUB_OUTPUT"''')
        self.assertNotIn('env', gate)
        restored[True] = original[True]
        restored['jobs']['plan']['if'] = original['jobs']['plan']['if']
        restored['jobs']['plan']['permissions'] = original['jobs']['plan']['permissions']
        restored['jobs']['plan']['steps'][1] = original['jobs']['plan']['steps'][1]
        self.assertEqual(restored, original)


if __name__ == '__main__':
    unittest.main()
