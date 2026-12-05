//! Leased native application profiles. Default keymaps and storage remain owned by KeyMap.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use heapless::Vec;
use rmk_types::action::{EncoderAction, KeyAction};
use rmk_types::protocol::rynk::RynkError;
use rmk_types::protocol::rynk::ergohaven::*;

// Ergohaven's full-profile library has sixteen layers, independently of model.
pub(crate) const MAX_LAYERS: usize = 16;
pub(crate) static CHANGED: Signal<crate::RawMutex, ()> = Signal::new();
type Name = Vec<u8, APPLICATION_LAYOUT_NAME_MAX>;
struct Names {
    active: bool,
    generation: u8,
    values: Vec<Name, MAX_LAYERS>,
}
static NAMES: Mutex<crate::RawMutex, RefCell<Names>> = Mutex::new(RefCell::new(Names {
    active: false,
    generation: 0,
    values: Vec::new(),
}));

/// Changes on publication/restoration, including changes on the same layer.
pub fn names_generation() -> u8 {
    NAMES.lock(|names| names.borrow().generation)
}

/// A live profile name, including an intentionally empty name. None means Default.
pub fn copy_layer_name(layer: u8, out: &mut [u8]) -> Option<usize> {
    NAMES.lock(|names| {
        let names = names.borrow();
        let name = names.active.then(|| names.values.get(layer as usize)).flatten()?;
        if out.len() < name.len() {
            return None;
        }
        out.fill(0);
        out[..name.len()].copy_from_slice(name);
        Some(name.len())
    })
}

pub(crate) struct ApplicationLayout<'a> {
    pub active_keys: &'a mut [KeyAction],
    pub staging_keys: &'a mut [KeyAction],
    pub active_encoders: &'a mut [EncoderAction],
    pub staging_encoders: &'a mut [EncoderAction],
    pub key_coverage: &'a mut [bool],
    pub encoder_coverage: &'a mut [bool],
    pub held_keys: &'a mut [Option<KeyAction>],
    pub held_encoders: &'a mut [Option<KeyAction>],
    pub names: &'a mut [[u8; APPLICATION_LAYOUT_NAME_MAX]],
    pub name_lengths: &'a mut [u8],
    pub name_coverage: &'a mut [bool],
    pub revision: u32,
    pub staging_revision: Option<u32>,
    pub deadline: Option<Instant>,
    pub staging_deadline: Option<Instant>,
}

impl ApplicationLayout<'_> {
    pub fn live(&self) -> bool {
        self.deadline.is_some_and(|deadline| Instant::now() < deadline)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        [self.deadline, self.staging_deadline].into_iter().flatten().min()
    }

    pub fn expire(&mut self) {
        let now = Instant::now();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            NAMES.lock(|names| {
                let mut names = names.borrow_mut();
                names.active = false;
                names.generation = names.generation.wrapping_add(1);
            });
        }
        if self.staging_deadline.is_some_and(|deadline| now >= deadline) {
            self.staging_revision = None;
            self.staging_deadline = None;
        }
    }

    pub fn begin(&mut self, revision: u32) {
        self.expire();
        self.staging_revision = Some(revision);
        self.key_coverage.fill(false);
        self.encoder_coverage.fill(false);
        self.name_coverage.fill(false);
        self.staging_deadline = Some(Instant::now() + Duration::from_millis(APPLICATION_LAYOUT_LEASE_MS));
        CHANGED.signal(());
    }

    pub fn check_staging(&mut self, revision: u32) -> Result<(), RynkError> {
        self.expire();
        if self.staging_revision != Some(revision) {
            return Err(RynkError::Invalid);
        }
        self.staging_deadline = Some(Instant::now() + Duration::from_millis(APPLICATION_LAYOUT_LEASE_MS));
        Ok(())
    }

    pub fn commit(&mut self, revision: u32) -> Result<(), RynkError> {
        self.check_staging(revision)?;
        if !self.key_coverage.iter().all(|&set| set)
            || !self.encoder_coverage.iter().all(|&set| set)
            || !self.name_coverage.iter().all(|&set| set)
        {
            return Err(RynkError::Invalid);
        }
        core::mem::swap(&mut self.active_keys, &mut self.staging_keys);
        core::mem::swap(&mut self.active_encoders, &mut self.staging_encoders);
        self.revision = revision;
        self.deadline = Some(Instant::now() + Duration::from_millis(APPLICATION_LAYOUT_LEASE_MS));
        self.staging_revision = None;
        self.staging_deadline = None;
        NAMES.lock(|names| {
            let mut names = names.borrow_mut();
            names.values.clear();
            for (name, &length) in self.names.iter().zip(self.name_lengths.iter()) {
                let _ = names.values.push(Name::from_slice(&name[..length as usize]).unwrap());
            }
            names.active = true;
            names.generation = names.generation.wrapping_add(1);
        });
        CHANGED.signal(());
        Ok(())
    }

    pub fn keepalive(&mut self, revision: u32) -> Result<(), RynkError> {
        self.expire();
        if !self.live() || self.revision != revision {
            return Err(RynkError::Invalid);
        }
        self.deadline = Some(Instant::now() + Duration::from_millis(APPLICATION_LAYOUT_LEASE_MS));
        CHANGED.signal(());
        Ok(())
    }

    pub fn deactivate(&mut self) {
        self.deadline = None;
        self.staging_deadline = None;
        self.staging_revision = None;
        NAMES.lock(|names| {
            let mut names = names.borrow_mut();
            if names.active {
                names.active = false;
                names.generation = names.generation.wrapping_add(1);
            }
        });
        // Press-time native actions survive until their physical releases.
        CHANGED.signal(());
    }
}
