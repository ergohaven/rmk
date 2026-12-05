#!/usr/bin/env python3
"""Verbatim production runner; simulated clock, event bus and keymap HAL."""
from pathlib import Path
import re, subprocess, tempfile, os
ROOT=Path(__file__).resolve().parents[1]
assert os.environ.get('AGENT_BUILD_CACHE')
s=(ROOT/'rmk/src/keyboard/auto_mouse_layer.rs').read_text().split('#[cfg(test)]')[0]
def block(s,start):
 a=s.index(start);o=s.index('{',a);i=o+1;d=1
 while d:
  d+=(s[i]=='{')-(s[i]=='}');i+=1
 return s[a:i]
s=s.replace(block(s,'impl Runnable for AutoMouseLayerRunner'), '')
s=re.sub(r'^use .*?;\n','',s,flags=re.M|re.S) if False else s
# Remove imports only (including multiline imports), docs and processor attrs.
s=re.sub(r'^use [\s\S]*?;\n','',s,flags=re.M)
s='\n'.join(l for l in s.splitlines() if not l.startswith('//!') and not l.startswith('///') and not l.startswith('#[processor') and not l.startswith('#[::rmk'))
prefix=r'''#![allow(dead_code,unused_imports)]
use std::{cell::Cell,ops::{Deref,DerefMut}};
macro_rules! warn { ($($t:tt)*)=>{}; } macro_rules! trace { ($($t:tt)*)=>{}; }
const AUTO_MOUSE_LAYER_MAX_NUM:usize=4;
#[derive(Clone,Debug)] struct Vec<T,const N:usize>(std::vec::Vec<T>);
impl<T,const N:usize> Vec<T,N>{fn new()->Self{Self(std::vec::Vec::new())} fn push(&mut self,v:T)->Result<(),()>{self.0.push(v);Ok(())}}
impl<T,const N:usize>Deref for Vec<T,N>{type Target=[T];fn deref(&self)->&[T]{&self.0}}
impl<T,const N:usize>DerefMut for Vec<T,N>{fn deref_mut(&mut self)->&mut [T]{&mut self.0}}
impl<'a,T,const N:usize>IntoIterator for &'a mut Vec<T,N>{type Item=&'a mut T;type IntoIter=std::slice::IterMut<'a,T>;fn into_iter(self)->Self::IntoIter{self.0.iter_mut()}}
impl<T,const N:usize>IntoIterator for Vec<T,N>{type Item=T;type IntoIter=std::vec::IntoIter<T>;fn into_iter(self)->Self::IntoIter{self.0.into_iter()}}
#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)] struct Instant(u64);
#[derive(Clone,Copy,Debug,PartialEq,Eq)] struct Duration(u64);
thread_local!{static NOW:Cell<u64>=const{Cell::new(0)};}
impl Instant {fn now()->Self{NOW.with(|n|Self(n.get()))} fn as_millis(self)->u64{self.0}}
impl Duration {fn from_millis(n:u64)->Self{Self(n)} fn as_millis(self)->u64{self.0}}
impl std::ops::Add<Duration> for Instant{type Output=Self;fn add(self,n:Duration)->Self{Self(self.0+n.0)}}
#[derive(Clone,Copy,PartialEq,Eq)] enum Axis{X,Y,Z,H,V}
#[derive(Clone,Copy)]enum AxisValType{Rel,Abs}
#[derive(Clone,Copy)]struct AxisEvent{typ:AxisValType,axis:Axis,value:i16}
#[derive(Clone,Copy)]struct PointingEvent{device_id:u8,axes:[AxisEvent;3]}
impl PointingEvent{fn has_relative_xy_motion(&self,t:u16)->bool{self.axes.iter().any(|a|matches!(a.typ,AxisValType::Rel)&&matches!(a.axis,Axis::X|Axis::Y)&&a.value.unsigned_abs()>=t)}}
#[derive(Clone,Copy,PartialEq,Eq)]enum HidKeyCode{No,A,LShift,Mouse1,MouseWheelUp,Again}
impl HidKeyCode{fn is_mouse_key(self)->bool{matches!(self,Self::Mouse1|Self::MouseWheelUp)}fn is_modifier(self)->bool{self==Self::LShift}fn to_hid_modifiers(self)->ModifierCombination{ModifierCombination(if self.is_modifier(){1}else{0})}}
#[derive(Clone,Copy,PartialEq,Eq)]enum KeyCode{Hid(HidKeyCode),Other}
#[derive(Clone,Copy)]enum Action{No,Key(KeyCode),KeyWithModifier(HidKeyCode,ModifierCombination),OneShotKey(HidKeyCode),Modifier(ModifierCombination),User(u8),Layer,Macro}
#[derive(Clone,Copy)]struct ModifierCombination(u8);impl ModifierCombination{fn new()->Self{Self(0)}fn into_bits(self)->u8{self.0}}
impl std::ops::BitOr for ModifierCombination{type Output=Self;fn bitor(self,b:Self)->Self{Self(self.0|b.0)}}
impl std::ops::BitAnd for ModifierCombination{type Output=Self;fn bitand(self,b:Self)->Self{Self(self.0&b.0)}}
impl std::ops::Not for ModifierCombination{type Output=Self;fn not(self)->Self{Self(!self.0)}}
#[derive(Clone)]struct AutoMouseLayerConfig{device_id:Option<u8>,target_layer:u8,timeout:Duration,threshold:u16,deactivate_on_key:bool,reset_timeout_on_key:bool,extra_mouse_keys:&'static[KeyCode]}
#[derive(Clone,Copy)]struct AutoMouseLayerConfigEvent{device_id:u8,enabled:bool,target_layer:u8,timeout_ms:u32,threshold:u16,qube_deactivate_on_key:Option<bool>}
mod event{pub(crate) use super::{Axis,AxisValType};}
struct LayerChangeEvent(u8);struct KeyboardEvent{pressed:bool}struct ActionEvent{action:Action,keyboard_event:KeyboardEvent}
struct KeyMap<'k>{active:Cell<bool>,cfg:[AutoMouseLayerConfig;1],p:core::marker::PhantomData<&'k()>}
impl KeyMap<'_>{fn num_layer(&self)->usize{16}fn auto_mouse_layer_configs(&self)->&[AutoMouseLayerConfig]{&self.cfg}fn activate_layer_if_inactive(&self,_:u8)->bool{!self.active.replace(true)}fn is_layer_active(&self,_:u8)->bool{self.active.get()}fn deactivate_layer_if_active(&self,_:u8){self.active.set(false);}}
fn run<F:std::future::Future>(f:F)->F::Output{use std::task::*;let w=Waker::noop();let mut cx=Context::from_waker(w);let mut f=std::pin::pin!(f);match f.as_mut().poll(&mut cx){Poll::Ready(v)=>v,_=>panic!("unexpected await")}}
fn map()->KeyMap<'static>{KeyMap{active:Cell::new(false),cfg:[AutoMouseLayerConfig{device_id:Some(0),target_layer:4,timeout:Duration(500),threshold:2,deactivate_on_key:false,reset_timeout_on_key:false,extra_mouse_keys:&[]}],p:core::marker::PhantomData}}
fn config(r:&mut AutoMouseLayerRunner<'_,'_>,t:u16,deactivate:bool){run(r.on_auto_mouse_layer_config_event(AutoMouseLayerConfigEvent{device_id:0,enabled:true,target_layer:4,timeout_ms:500,threshold:t,qube_deactivate_on_key:Some(deactivate)}));}
fn motion(r:&mut AutoMouseLayerRunner<'_,'_>,time:u64,x:i16,y:i16){NOW.with(|n|n.set(time));run(r.on_pointing_event(PointingEvent{device_id:0,axes:[AxisEvent{typ:AxisValType::Rel,axis:Axis::X,value:x},AxisEvent{typ:AxisValType::Rel,axis:Axis::Y,value:y},AxisEvent{typ:AxisValType::Rel,axis:Axis::Z,value:0}]}));}
fn key(r:&mut AutoMouseLayerRunner<'_,'_>,a:Action,pressed:bool){run(r.on_action_event(ActionEvent{action:a,keyboard_event:KeyboardEvent{pressed}}));}
'''
tests=r'''
#[test]fn velvet_accumulated_diagonal_and_zero_threshold(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,4,false);motion(&mut r,1,1,-1);assert!(!m.active.get());motion(&mut r,2,1,-1);assert!(m.active.get(),"two diagonal nudges must accumulate");run(r.on_deadline());m.active.set(false);config(&mut r,0,false);motion(&mut r,3,0,0);assert!(!m.active.get());motion(&mut r,4,1,0);assert!(m.active.get());}
#[test]fn velvet_normal_pressed_clears_but_modifiers_mouse_mode_layer_macro_release_preserve(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,2,true);motion(&mut r,1,5,0);for a in [Action::Key(KeyCode::Hid(HidKeyCode::LShift)),Action::Modifier(ModifierCombination(1)),Action::KeyWithModifier(HidKeyCode::No,ModifierCombination(1)),Action::Key(KeyCode::Hid(HidKeyCode::Mouse1)),Action::Key(KeyCode::Hid(HidKeyCode::MouseWheelUp)),Action::User(10),Action::Layer,Action::Macro,Action::Key(KeyCode::Hid(HidKeyCode::Again))]{key(&mut r,a,true);assert!(m.active.get());}key(&mut r,Action::Key(KeyCode::Hid(HidKeyCode::A)),false);assert!(m.active.get());key(&mut r,Action::Key(KeyCode::Hid(HidKeyCode::A)),true);assert!(!m.active.get(),"normal key must release auto-owned layer");}
#[test]fn velvet_pause_expiry_before_zero_and_long_idle(){for idle_poll in [false,true]{let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,4,false);motion(&mut r,0,2,0);if idle_poll{for time in [501,10000,65537,131073]{motion(&mut r,time,0,0);}}motion(&mut r,131074,2,0);assert!(!m.active.get());motion(&mut r,131075,2,0);assert!(m.active.get());}}
#[test]fn velvet_active_renews_on_small_motion_and_manual_not_owned(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,100,true);motion(&mut r,1,i16::MIN,i16::MIN);assert!(m.active.get());motion(&mut r,400,1,0);NOW.with(|n|n.set(899));run(r.on_deadline());assert!(m.active.get());NOW.with(|n|n.set(900));run(r.on_deadline());assert!(!m.active.get());m.active.set(true);motion(&mut r,1000,100,0);key(&mut r,Action::No,true);assert!(m.active.get());NOW.with(|n|n.set(2000));run(r.on_deadline());assert!(m.active.get());}
#[test]fn velvet_deactivate_off_keeps_deadline(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,2,false);motion(&mut r,10,5,0);key(&mut r,Action::No,true);assert!(m.active.get());NOW.with(|n|n.set(510));run(r.on_deadline());assert!(!m.active.get());}
'''
tests += '\n#[test]fn velvet_exact_pending_boundary_and_u64_wrap(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,4,true);motion(&mut r,1,2,0);motion(&mut r,501,2,0);assert!(m.active.get());NOW.with(|n|n.set(1001));run(r.on_deadline());motion(&mut r,2000,2,0);key(&mut r,Action::No,true);motion(&mut r,2001,2,0);assert!(!m.active.get());let e=&mut r.entries[0];e.pending_travel=2;e.last_pending_motion_ms=u64::MAX-100;let event=PointingEvent{device_id:0,axes:[AxisEvent{typ:AxisValType::Rel,axis:Axis::X,value:2};3]};assert!(motion_arms(e,&event,Instant(100)));e.pending_travel=2;e.last_pending_motion_ms=u64::MAX-1000;let event=PointingEvent{device_id:0,axes:[AxisEvent{typ:AxisValType::Rel,axis:Axis::X,value:0};3]};assert!(!motion_arms(e,&event,Instant(100)));assert_eq!(e.pending_travel,0);}\n#[test]fn velvet_config_disable_move_and_legacy_per_report_guard(){let m=map();let mut r=AutoMouseLayerRunner::new(&m);config(&mut r,4,false);motion(&mut r,1,4,0);run(r.on_auto_mouse_layer_config_event(AutoMouseLayerConfigEvent{device_id:0,enabled:false,target_layer:4,timeout_ms:500,threshold:4,qube_deactivate_on_key:Some(false)}));assert!(!m.active.get());motion(&mut r,2,100,0);assert!(!m.active.get());m.active.set(true);run(r.on_auto_mouse_layer_config_event(AutoMouseLayerConfigEvent{device_id:0,enabled:true,target_layer:5,timeout_ms:500,threshold:4,qube_deactivate_on_key:Some(true)}));motion(&mut r,3,100,0);key(&mut r,Action::No,true);assert!(m.active.get());m.active.set(false);run(r.on_auto_mouse_layer_config_event(AutoMouseLayerConfigEvent{device_id:0,enabled:true,target_layer:4,timeout_ms:500,threshold:2,qube_deactivate_on_key:None}));motion(&mut r,4,1,0);motion(&mut r,5,1,0);assert!(!m.active.get());motion(&mut r,6,2,0);assert!(m.active.get());}\n'
with tempfile.TemporaryDirectory(prefix='velvet-runtime-') as tmp:
 p=Path(tmp)/'test.rs';p.write_text(prefix+s+tests);exe=Path(tmp)/'probe'
 subprocess.run(['rustc','--edition=2024','--test',str(p),'-o',str(exe)],check=True)
 subprocess.run([str(exe),'--test-threads=1'],check=True)
