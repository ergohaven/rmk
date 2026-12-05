"""Architectural RED for one screen engine, separate from raster characterization."""
from pathlib import Path
import os
R=Path(__file__).resolve().parents[1]
assert os.getenv('AGENT_BUILD_CACHE')
p=R/'keyboards/common/qube_screen.rs'
assert p.exists(),'Two independent Qube screen engines remain'
s=p.read_text()
assert s.count('async fn run_screen(')==1
assert s.count('struct StripeLcd')==1
assert s.count('enum UiEv')==1
assert 'POLICY.fast_modifiers' in s and 'POLICY.pointing_quiet_ms' in s
for family in ['classic_qube','k04']:
 t=(R/f'keyboards/{family}/src/qube_display.rs').read_text()
 assert 'qube_screen.rs' in t and 'async fn run_screen' not in t
 assert len(t.splitlines())<80
print('PASS one production screen/event/stripe engine, explicit family policy')
