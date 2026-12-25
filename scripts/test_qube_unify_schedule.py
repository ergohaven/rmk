"""Execute real production scheduling gates; clock and pointing activity simulated."""
from pathlib import Path
import os,re,subprocess
R=Path(__file__).resolve().parents[1]
assert os.getenv('AGENT_BUILD_CACHE')
s=(R/'keyboards/common/qube_screen.rs').read_text()
def fn(sig):
 a=s.index(sig);b=s.index('{',a)+1;d=1
 while d:d+=(s[b]=='{')-(s[b]=='}');b+=1
 return s[a:b]
# Run the production startup sequence up to the first LCD write.
run_screen=fn('async fn run_screen(')
assert run_screen.count('LayerChangeEvent::subscriber()') == 1, 'Keep the same layer subscription across LCD startup'
startup=run_screen.split('{',1)[1].split('self.redraw().await',1)[0]
def channels(body):
    return set(re.findall(r'(\w+)::subscriber\(\)', body))
late_channels = channels(run_screen) - channels(startup)
# The other display channels have no role in the layer snapshot.
startup='\n'.join(line for line in startup.splitlines() if '::subscriber()' not in line or 'LayerChangeEvent::' in line)
code='''#![allow(dead_code)]
#[path="'''+str(R/'keyboards/common/qube_profiles.rs')+'''"] mod profiles;
extern crate self as rmk;
#[derive(Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Debug)] struct Duration(u64);
impl Duration {const MIN:Self=Self(0);const fn from_millis(n:u64)->Self{Self(n)}fn checked_sub(self,o:Self)->Option<Self>{self.0.checked_sub(o.0).map(Self)}}
struct Instant(u64);impl Instant {fn elapsed(&self)->Duration{Duration(self.0)}}
mod split {pub mod ble {pub mod central {pub fn pointing_quiet_period_remaining(d:crate::Duration)->crate::Duration {d.checked_sub(crate::Duration(37)).unwrap_or(crate::Duration::MIN)}}}}
struct Screen {min_interval:Duration,last_render:Instant,last_modifier_render:Instant,pending:bool,modifier_pending:bool}
const POLICY: profiles::ScreenPolicy = if cfg!(qube_k04_screen) {profiles::K04_SCREEN}else{profiles::CLASSIC_SCREEN};
const POINTING_REDRAW_QUIET_PERIOD: Duration = Duration::from_millis(POLICY.pointing_quiet_ms);
const MODIFIER_REDRAW_MIN_INTERVAL: Duration = Duration::from_millis(16);
impl Screen {
'''+''.join(fn(sig)+'\n' for sig in ['fn redraw_wait(', 'fn modifier_redraw_wait(', 'fn next_redraw_wait('])+'''}
struct KeyMap(u8);
impl KeyMap {
    fn active_layer(&self) -> u8 {
        assert!(SUBSCRIBED.get(), "subscribe before reading the active layer");
        self.0
    }
}
struct LayerChangeEvent;
thread_local! { static SUBSCRIBED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
impl LayerChangeEvent {
    fn subscriber() -> Self { SUBSCRIBED.set(true); Self }
}
impl Drop for LayerChangeEvent {
    fn drop(&mut self) { SUBSCRIBED.set(false); }
}
struct Context { layer: u8 }
struct Startup { keymap: KeyMap, ctx: Context, pending: bool }
impl Startup {
    fn sync_host_data(&mut self) {}
    #[allow(unused_mut, unused_variables)]
    fn first_frame(&mut self) -> (u8, bool) {
        '''+startup+'''
        (self.ctx.layer, SUBSCRIBED.get())
    }
}
#[test] fn first_frame_has_active_layer_and_live_subscription() {
    for layer in [2, 0, 7] {
        let mut screen = Startup { keymap: KeyMap(layer), ctx: Context { layer: 0 }, pending: false };
        assert_eq!(screen.first_frame(), (layer, true));
        assert!(screen.pending);
    }
}
#[test] fn exact_family_gate_budget_and_modifier_priority() {
 for elapsed in [0,1,16,79,80,81,250] {for modifier in [0,1,16,17,80] {
 let mut s=Screen {min_interval:Duration(80),last_render:Instant(elapsed),last_modifier_render:Instant(modifier),pending:false,modifier_pending:false};
 let regular=80u64.saturating_sub(elapsed).max(if POLICY.fast_modifiers {63}else{0});
 assert_eq!(s.redraw_wait(),Duration(regular));
 assert_eq!(s.modifier_redraw_wait(),Duration(16u64.saturating_sub(modifier)));
 assert_eq!(s.next_redraw_wait(),None);s.pending=true;assert_eq!(s.next_redraw_wait(),Some(Duration(regular)));
 if POLICY.fast_modifiers {s.modifier_pending=true;assert_eq!(s.next_redraw_wait(),Some(Duration(regular.min(16u64.saturating_sub(modifier)))));}
 }}
}
'''
c=Path(os.environ['AGENT_BUILD_CACHE'])/'qube-unify-probes';c.mkdir(exist_ok=True);p=c/'schedule.rs';p.write_text(code)
for family in ['classic','k04']:
 cmd=['rustc','--edition=2021','--test',str(p),'-o',str(c/'schedule')]+(['--cfg','qube_k04_screen'] if family=='k04' else [])
 subprocess.run(cmd,check=True);subprocess.run([str(c/'schedule')],check=True)

assert late_channels == {'KeyboardEvent'}, late_channels
