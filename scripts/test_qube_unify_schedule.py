"""Execute real production scheduling gates; clock and pointing activity simulated."""
from pathlib import Path
import os,subprocess
R=Path(__file__).resolve().parents[1]
assert os.getenv('AGENT_BUILD_CACHE')
s=(R/'keyboards/common/qube_screen.rs').read_text()
def fn(sig):
 a=s.index(sig);b=s.index('{',a)+1;d=1
 while d:d+=(s[b]=='{')-(s[b]=='}');b+=1
 return s[a:b]
code='''#![allow(dead_code)]
#[path="'''+str(R/'keyboards/common/qube_profiles.rs')+'''"] mod profiles;
extern crate self as rmk;
#[derive(Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Debug)] struct Duration(u64);
impl Duration {const MIN:Self=Self(0);const fn from_millis(n:u64)->Self{Self(n)}fn checked_sub(self,o:Self)->Option<Self>{self.0.checked_sub(o.0).map(Self)}}
struct Instant(u64);impl Instant {fn elapsed(&self)->Duration{Duration(self.0)}}
mod split {pub mod ble {pub mod central {pub fn pointing_quiet_period_remaining(d:crate::Duration)->crate::Duration {d.checked_sub(crate::Duration(37)).unwrap_or(crate::Duration::MIN)}}}}
struct Screen {min_interval:Duration,last_render:Instant,last_modifier_render:Instant,last_layer_render:Instant,pending:bool,modifier_pending:bool,layer_pending:bool}
const POLICY: profiles::ScreenPolicy = if cfg!(qube_k04_screen) {profiles::K04_SCREEN}else{profiles::CLASSIC_SCREEN};
const POINTING_REDRAW_QUIET_PERIOD: Duration = Duration::from_millis(POLICY.pointing_quiet_ms);
const INTERACTIVE_REDRAW_MIN_INTERVAL: Duration = Duration::from_millis(12);
impl Screen {
'''+''.join(fn(sig)+'\n' for sig in ['fn redraw_wait(', 'fn modifier_redraw_wait(', 'fn layer_redraw_wait(', 'fn next_redraw_wait('])+'''}
#[test] fn exact_family_gate_budget_and_modifier_priority() {
 for elapsed in [0,1,16,79,80,81,250] {for modifier in [0,1,12,13,80] {
 let mut s=Screen {min_interval:Duration(80),last_render:Instant(elapsed),last_modifier_render:Instant(modifier),last_layer_render:Instant(modifier),pending:false,modifier_pending:false,layer_pending:false};
 let regular=80u64.saturating_sub(elapsed).max(if POLICY.fast_modifiers {63}else{0});
 assert_eq!(s.redraw_wait(),Duration(regular));
 assert_eq!(s.modifier_redraw_wait(),Duration(12u64.saturating_sub(modifier)));
 assert_eq!(s.layer_redraw_wait(),Duration(12u64.saturating_sub(modifier)));
 assert_eq!(s.next_redraw_wait(),None);s.pending=true;assert_eq!(s.next_redraw_wait(),Some(Duration(regular)));
 if POLICY.fast_modifiers {s.modifier_pending=true;assert_eq!(s.next_redraw_wait(),Some(Duration(regular.min(12u64.saturating_sub(modifier)))));}
 s.layer_pending=true;assert_eq!(s.next_redraw_wait(),Some(Duration(regular.min(12u64.saturating_sub(modifier)))));
 }}
}
'''
c=Path(os.environ['AGENT_BUILD_CACHE'])/'qube-unify-probes';c.mkdir(exist_ok=True);p=c/'schedule.rs';p.write_text(code)
for family in ['classic','k04']:
 cmd=['rustc','--edition=2021','--test',str(p),'-o',str(c/'schedule')]+(['--cfg','qube_k04_screen'] if family=='k04' else [])
 subprocess.run(cmd,check=True);subprocess.run([str(c/'schedule')],check=True)
