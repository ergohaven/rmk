import pathlib,os,subprocess,sys,json,hashlib
r=pathlib.Path(__file__).resolve().parents[1];e=pathlib.Path(os.environ['VELVET_EVIDENCE'])
p=(r/'keyboards/common/velvet_pointing.rs').read_text();p=p[p.index('pub(crate) const SETTINGS_VERSION:'):p.index('pub(crate) fn cpi_from_packet(')]
s=(r/'keyboards/common/velvet_device_settings.rs').read_text();s=s[s.index('const SETTING_KEYS:'):s.index('#[processor(')]
tail=(r/'keyboards/common/velvet_device_settings.rs').read_text();tail=tail[tail.index('fn settings_packet()'):]
header='''
use std::sync::atomic::{AtomicU8,Ordering};
struct VialDeviceSettingsData { data: [u8;224], len:u8 }
struct VialDeviceSettings<'a> {setting_keys:&'a [u16],get_setting:fn(u16,&mut[u8])->Option<usize>,set_setting:fn(u16,&[u8])->bool,serialize:fn()->VialDeviceSettingsData,deserialize:fn(&[u8]),on_keymap_loaded:Option<fn()>}
struct PeripheralSettingsEvent([u8;27]);
static EVENTS:AtomicU8=AtomicU8::new(0);
fn publish_event(_:PeripheralSettingsEvent){EVENTS.fetch_add(1,Ordering::Relaxed);}
mod layer_names {
 pub const SERIALIZED_LEN:usize=210;
 pub fn on_keymap_loaded(){} pub fn get_setting(_:u16,_:&mut[u8])->Option<usize>{None}
 pub fn set_setting(_:u16,_:&[u8])->bool{false}
 pub fn serialize()->super::VialDeviceSettingsData{super::VialDeviceSettingsData{data:[0x42;224],len:210}}
 pub fn deserialize(_:&[u8]){}
}
'''
use='use velvet_pointing::*;\n'
tests=r'''
#[test]
fn new_controls_round_trip_without_changing_trackball_or_legacy_fields() {
 let api=vial_device_settings();
 let mut legacy=(api.serialize)().data;
 legacy[210+IDX_AUTO_LAYER]=9;
 legacy[210+IDX_AUTO_LAYER_TIMEOUT]=4;
 legacy[210+IDX_MODE]=3;
 legacy[210+IDX_FLAGS]=FLAG_STICKY;
 (api.deserialize)(&legacy[..221]);
 assert!(api.setting_keys.contains(&339), "threshold missing from native discovery");
 assert!(api.setting_keys.contains(&335));
 assert_eq!((get(339),get(335),get(334),get(141)),(2,0,1,1));
 let unchanged=(api.serialize)();
 let before=EVENTS.load(Ordering::Relaxed);
 assert!(!(api.set_setting)(339,&[]));
 assert_eq!(EVENTS.load(Ordering::Relaxed),before);
 for (threshold,expected,flag) in [(255,100,1),(73,73,0),(0,0,1)] {
   let before=EVENTS.load(Ordering::Relaxed);
   assert!((api.set_setting)(339,&[threshold]));
   assert!((api.set_setting)(335,&[flag]));
   assert_eq!(EVENTS.load(Ordering::Relaxed),before+2);
   let saved=(api.serialize)();
   assert_eq!(saved.len,if cfg!(feature="qube"){221}else{224});
   assert_eq!(&saved.data[..210], &unchanged.data[..210]);
   if !cfg!(feature="qube") { assert_eq!(&saved.data[210..221],&legacy[210..221]); }
   (api.deserialize)(&legacy[..221]);
   (api.deserialize)(&saved.data[..usize::from(saved.len)]);
   assert_eq!((get(339),get(335),get(334),get(141)),(expected,flag,1,1));
   assert_eq!((get(143),get(324),get(135)),(9,4,3));
   assert_eq!(auto_layer_controls(&settings_packet()),(expected,flag!=0));
 }
 if !cfg!(feature="qube") {
   let mut corrupt=(api.serialize)().data; corrupt[221]=0xFF;
   (api.deserialize)(&corrupt);
   assert_eq!((get(339),get(335),get(143),get(324)),(2,0,9,4));
   let saved=(api.serialize)(); (api.deserialize)(&saved.data[..223]);
   assert_eq!((get(339),get(335)),(2,0));
 }
}

fn get(id:u16)->u8 { let mut out=[0]; assert_eq!(get_setting(id,&mut out), Some(1)); out[0] }
#[test]
fn legacy_timeout_ids_extend_without_renumbering() {
 let owner=vial_device_settings();
 assert!(owner.setting_keys.contains(&324));
 let mut old=(owner.serialize)().data;
 old[210+IDX_AUTO_LAYER]=9;
 old[210+IDX_DPI]=13;
 for id in 0..6 {
   old[210+IDX_AUTO_LAYER_TIMEOUT]=id;
   (owner.deserialize)(&old[..221]);
   assert_eq!(get(324),id);
   assert_eq!(get(143),9);assert_eq!(get(121),13);
 }
 for id in 0..20 {
   assert!((owner.set_setting)(324,&[id]));
   assert_eq!(get(324),id,"stored timeout ID {id}");
   let saved=(owner.serialize)();
   (owner.deserialize)(&old[..221]);
   (owner.deserialize)(&saved.data[..usize::from(saved.len)]);
   assert_eq!(get(324),id,"reloaded timeout ID {id}");
   assert_eq!(&saved.data[..210],&[0x42;210]);
 }
 assert!((owner.set_setting)(324,&[255]));assert_eq!(get(324),19);
}
'''
c=pathlib.Path(os.environ['AGENT_BUILD_CACHE'])/'native-settings-test';c.mkdir(exist_ok=True)
f=c/'test.rs'
timeouts = r/'keyboards/common/velvet_auto_layer_timeouts.in'
if timeouts.exists():
    (c/timeouts.name).write_bytes(timeouts.read_bytes())
runner = sys.argv[2].startswith('runtime_')
if runner:
    helper=r/'scripts/probe_velvet_auto_layer_runtime.py'
    ns: dict = {'__file__':str(helper)}
    exec(helper.read_text().split('with tempfile.TemporaryDirectory')[0],ns)
    pointing=(r/'keyboards/common/velvet_pointing.rs').read_text()
    model=pointing[pointing.index('#[derive(Clone, Copy, PartialEq, Eq)]\nenum Mode'):pointing.index('    fn pointing_mode(')]+'}\n'
    cfg_event=ns['block'](pointing,'AutoMouseLayerConfigEvent {')
    layer_mode=ns['block'](pointing,'self.layer_mode = match layer {')
    current_mode=ns['block'](pointing,'    fn current_mode(')
    runtime="""
struct ModeKey(Option<Mode>);
impl ModeKey {fn mode_override(&self)->Option<Mode>{self.0}}
struct Owner { settings:Settings, mode_key:ModeKey, layer_mode:Option<Mode>, qube_forced_normal:bool }
impl Owner {
 CURRENT_MODE
 fn select_layer(&mut self,layer:u8){LAYER_MODE;}
 fn config(&self)->AutoMouseLayerConfigEvent { let mode=self.current_mode(); CONFIG_EVENT }
}
#[test]
fn runtime_global_controls_follow_all_modes_and_timeout_presets() {
 let m=map();let mut r=AutoMouseLayerRunner::new(&m);
 let mut owner=Owner{settings:Settings::defaults(),mode_key:ModeKey(None),layer_mode:None,qube_forced_normal:false};
 let mut packet=default_settings_packet();
 let original=owner.config();
 assert_eq!(original.threshold,5,"default threshold must use the shared percent conversion");
 assert_eq!(original.qube_deactivate_on_key,Some(false));
 run(r.on_auto_mouse_layer_config_event(original));
 for n in 1..5{motion(&mut r,n,1,0);assert!(!m.active.get());}
 motion(&mut r,5,-1,0);assert!(m.active.get());
 now_and_poll(&mut r,505);assert!(!m.active.get());
 for (i,duration) in [250,500,750,1000,1250,1500,50,100,150,200,300,350,400,450,1750,2000,2250,2500,2750,3000].into_iter().enumerate(){
   packet[IDX_AUTO_LAYER_TIMEOUT]=i as u8; encode_auto_layer(&mut packet,0,true);
   packet[IDX_MODE]=(i%4) as u8; packet[IDX_AUTO_FLAGS]=(packet[IDX_AUTO_FLAGS]&0xf0)|1<<(i%4);
   owner.settings=Settings::from_packet(&packet).unwrap();
   let config=owner.config(); assert!(config.enabled); assert_eq!(config.timeout_ms,duration);
   run(r.on_auto_mouse_layer_config_event(config));
   let time=1000+i as u64*4000;
   motion(&mut r,time,0,0);assert!(!m.active.get());
   motion(&mut r,time+1,1,0);assert!(m.active.get());
   key(&mut r,Action::Key(KeyCode::Hid(HidKeyCode::Mouse1)),true);assert!(m.active.get());
   key(&mut r,Action::Key(KeyCode::Hid(HidKeyCode::A)),false);assert!(m.active.get());
   key(&mut r,Action::Key(KeyCode::Hid(HidKeyCode::A)),true);assert!(!m.active.get());
   motion(&mut r,time+2,1,0);assert!(m.active.get());
   now_and_poll(&mut r,time+1+u64::from(duration));assert!(m.active.get());
   now_and_poll(&mut r,time+2+u64::from(duration));assert!(!m.active.get());
 }
}
fn now_and_poll(r:&mut AutoMouseLayerRunner<'_,'_>,time:u64){NOW.with(|n|n.set(time));run(r.on_deadline());}
#[test]
fn runtime_sticky_override_keeps_controls_reachable_without_any_new_mode_bits() {
 let mut packet=default_settings_packet();
 packet[IDX_FLAGS]|=FLAG_STICKY;
 packet[IDX_AUTO_LAYER]=LAYER_SCROLL;
 let mut owner=Owner{settings:Settings::from_packet(&packet).unwrap(),mode_key:ModeKey(None),layer_mode:None,qube_forced_normal:false};
 owner.select_layer(LAYER_SCROLL);
 assert!(owner.current_mode()==Mode::Cursor,"auto target must not select legacy scroll mode");
 owner.mode_key.0=Some(Mode::Text);
 assert!(owner.config().enabled,"latched mode must retain access to automatic layer");
 owner.select_layer(LAYER_SNIPER);
 assert!(owner.current_mode()==Mode::Text);
 packet[IDX_AUTO_FLAGS]=0;owner.settings=Settings::from_packet(&packet).unwrap();
 assert!(!owner.config().enabled,"sticky cannot enable automatic layer if all mode flags are off");
}
""".replace('CONFIG_EVENT',cfg_event).replace('LAYER_MODE',layer_mode).replace('CURRENT_MODE',current_mode)
    f.write_text(ns['prefix']+ns['s']+p+model+ns['tests']+runtime)
else:
    f.write_text(header+'mod velvet_pointing {\n'+p+'\n}\n'+use+s+tail+tests)
cfg = ['--cfg', 'feature="qube"'] if '--qube' in sys.argv else []
inputs=['keyboards/common/velvet_pointing.rs','keyboards/common/velvet_device_settings.rs',
        'keyboards/common/layer_names.rs','scripts/test_velvet_settings_parity.py']
assert 'SERIALIZED_LEN: usize = STORAGE_HEADER_LEN + LAYER_NAME_COUNT * STORAGE_ENTRY_LEN;' in (r/inputs[2]).read_text()
if runner: inputs += ['scripts/probe_velvet_auto_layer_runtime.py', 'rmk/src/keyboard/auto_mouse_layer.rs']
if timeouts.exists(): inputs.append(str(timeouts.relative_to(r)))
stage=sys.argv[1]
for name in inputs:
 data=(r/name).read_bytes(); digest=hashlib.sha256(data).hexdigest()
 target=e/'sources'/digest; target.parent.mkdir(exist_ok=True)
 if not target.exists(): target.write_bytes(data)
 print(f'{digest} {name}',flush=True)
a=subprocess.run(['rustc','--edition=2024','--test',*cfg,str(f),'-o',str(c/'test')],text=True,capture_output=True)
b=subprocess.run([str(c/'test'),sys.argv[2],'--exact','--nocapture'],text=True,capture_output=True) if a.returncode==0 else None
out=a.stdout+a.stderr+(b.stdout+b.stderr if b else '')
(e/f'owner-{stage}.log').write_text(out)
print(out)
status=a.returncode if b is None else b.returncode
(e/f'owner-{stage}.exit').write_text(str(status))
sys.exit(status)
