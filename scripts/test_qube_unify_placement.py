"""Architecture RED + production profile/factory transform host execution.
Substitutions: Cargo/HAL absent; rustc executes exact shared profile and transform.
ELF placement and live stack budgets are separately required in verify.py.
"""
from pathlib import Path
import os, subprocess, hashlib
R=Path(__file__).resolve().parents[1]
assert os.getenv('AGENT_BUILD_CACHE')
p=R/'keyboards/common/qube_profiles.rs'
assert p.exists(), 'No authoritative Qube profile/static-placement policy'
s=(R/'keyboards/k04/build.rs').read_text()
assert 'profile.static_keymap' in s, 'fullsize static placement not selected independently'
assert 'profile.remove_adjust_outputs' in s, 'factory transform must remain a separate small-only policy'
a=(R/'rmk-macro/src/codegen/orchestrator.rs').read_text()
region=a[a.index('    let keymap_data_init ='):a.index('    if hardware.storage.is_some()',a.index('    let keymap_data_init ='))]
assert region.count('static QUBE_KEYMAP_DATA:')==2, 'one static owner in each mutually exclusive constructor branch'
assert region.count('#[cfg(qube_static_keymap)]')==4
assert '.init_with(' not in region
start=s.index('fn qube_small_factory_layout(');end=s.index('\nfn configured_path',start)
code=f'#[path = "{p}"] mod profiles;\n'+s[start:end]+'''\nfn main() {
 for (pid,small) in [(0x71,false),(0x72,true),(0x73,true)] {
 let p=profiles::lookup(pid).unwrap(); assert!(p.static_keymap);assert_eq!(p.remove_adjust_outputs,small);
 }
 assert!(profiles::lookup(0x74).is_none());
 let source=std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
 let full=profiles::lookup(0x71).unwrap();
 let actual=if full.remove_adjust_outputs {qube_small_factory_layout(&source)} else {source.clone()};assert_eq!(actual.as_bytes(),source.as_bytes());
 for name in ["keyboard_qube_mini.toml","keyboard_qube_micro.toml"] {
 let s=std::fs::read_to_string(std::path::Path::new(&std::env::args().nth(1).unwrap()).parent().unwrap().join(name)).unwrap();
 let transformed=qube_small_factory_layout(&s);
 assert_eq!(transformed,s.replace("User37","No").replace("User38","No").replace("User39","No"));
 }
 println!("PASS production profile selection/fullsize exact bytes/small transforms");
}\n'''
c=Path(os.environ['AGENT_BUILD_CACHE'])/'qube-unify-probes';c.mkdir(exist_ok=True)
(c/'placement.rs').write_text(code)
subprocess.run(['rustc','--edition=2021',str(c/'placement.rs'),'-o',str(c/'placement')],check=True)
subprocess.run([str(c/'placement'),str(R/'keyboards/k04/keyboard_qube.toml')],check=True)
for path in [p,R/'keyboards/k04/build.rs',R/'rmk-macro/src/codegen/orchestrator.rs']:print(path.relative_to(R),hashlib.sha256(path.read_bytes()).hexdigest())
