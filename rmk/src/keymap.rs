use core::cell::RefCell;

use rmk_types::action::Action;

use embassy_time::Duration;
use rmk_types::action::{EncoderAction, KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
use rmk_types::morse::{Morse, MorseProfile};
#[cfg(all(feature = "storage", feature = "host"))]
use {
    crate::{boot::reboot_keyboard, storage::Storage},
    embedded_storage_async::nor_flash::NorFlash,
};

use crate::config::{BehaviorConfig, Hand, MagicConfig, MouseKeyConfig, OneShotModifiersConfig, PositionalConfig};
use crate::event::{KeyboardEvent, KeyboardEventSource, LayerChangeEvent, publish_event};
use crate::input_device::rotary_encoder::Direction;
use crate::keyboard::combo::Combo;
use crate::keyboard::macros::Macros;
#[cfg(feature = "host_lock")]
use crate::matrix::MatrixState;

pub(crate) const HOLD_BUFFER_SIZE: usize = 16;

/// All allocated data needed to build a [`KeyMap`].
pub struct KeymapData<
    const ROW: usize,
    const COL: usize,
    const NUM_LAYER: usize,
    const NUM_ENCODER: usize = 0,
    const NUM_TOUCHPAD: usize = 0,
> {
    /// Per-layer key actions
    pub(crate) keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
    /// Per-layer encoder actions
    pub(crate) encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    /// Per-layer touchpad gesture actions
    pub(crate) touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    application_keys: [[[[KeyAction; COL]; ROW]; NUM_LAYER]; 2],
    #[cfg(feature = "ergohaven_rynk")]
    application_encoders: [[[EncoderAction; NUM_ENCODER]; NUM_LAYER]; 2],
    #[cfg(feature = "ergohaven_rynk")]
    application_key_coverage: [[[bool; COL]; ROW]; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    application_encoder_coverage: [[bool; NUM_ENCODER]; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    application_names: [[u8; 22]; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    application_name_lengths: [u8; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    application_name_coverage: [bool; NUM_LAYER],
    #[cfg(feature = "ergohaven_rynk")]
    held_actions: [[Option<KeyAction>; COL]; ROW],
    #[cfg(feature = "ergohaven_rynk")]
    held_encoder_actions: [[Option<KeyAction>; 2]; NUM_ENCODER],
    /// Per-layer activation flags
    layer_state: [bool; NUM_LAYER],
    /// Layer cache for key positions
    layer_cache: [[u8; COL]; ROW],
    /// Layer cache for encoder directions
    encoder_layer_cache: [[u8; 2]; NUM_ENCODER],
    /// Layer cache for touchpad gestures
    touch_layer_cache: [[u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
    /// VIA/Vial layout options; persisted via `LayoutOption`
    pub(crate) layout_option: u32,
    /// The macro buffer, see [`crate::keyboard::macros`].
    #[cfg(feature = "host")]
    pub(crate) macros: [u8; crate::MACRO_SPACE_SIZE],
    /// Whether flash holds the buffer; otherwise it is seeded from the defaults.
    #[cfg(feature = "host")]
    pub(crate) macros_stored: bool,
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize> KeymapData<ROW, COL, NUM_LAYER, 0> {
    /// Create keymap data for a keyboard without encoders.
    pub const fn new(keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER]) -> Self {
        Self::new_with_encoder(keymap, [const { [] }; NUM_LAYER])
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Create keymap data for a keyboard with encoders.
    pub const fn new_with_encoder(
        keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
        encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    ) -> Self {
        Self {
            keymap,
            encoder_map,
            touch_map: [const { [] }; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            application_keys: [[[[KeyAction::No; COL]; ROW]; NUM_LAYER]; 2],
            #[cfg(feature = "ergohaven_rynk")]
            application_encoders: [[[EncoderAction {
                clockwise: KeyAction::No,
                counter_clockwise: KeyAction::No,
            }; NUM_ENCODER]; NUM_LAYER]; 2],
            #[cfg(feature = "ergohaven_rynk")]
            application_key_coverage: [[[false; COL]; ROW]; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            application_encoder_coverage: [[false; NUM_ENCODER]; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            application_names: [[0; 22]; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            application_name_lengths: [0; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            application_name_coverage: [false; NUM_LAYER],
            #[cfg(feature = "ergohaven_rynk")]
            held_actions: [[None; COL]; ROW],
            #[cfg(feature = "ergohaven_rynk")]
            held_encoder_actions: [[None; 2]; NUM_ENCODER],
            layer_state: [false; NUM_LAYER],
            layer_cache: [[0; COL]; ROW],
            encoder_layer_cache: [[0u8; 2]; NUM_ENCODER],
            touch_layer_cache: [],
            layout_option: 0,
            #[cfg(feature = "host")]
            macros: [0; crate::MACRO_SPACE_SIZE],
            #[cfg(feature = "host")]
            macros_stored: false,
        }
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Add the touch map of a keyboard with touchpads.
    pub const fn with_touch<const NUM_TOUCHPAD: usize>(
        self,
        touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    ) -> KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD> {
        KeymapData {
            keymap: self.keymap,
            encoder_map: self.encoder_map,
            touch_map,
            #[cfg(feature = "ergohaven_rynk")]
            application_keys: self.application_keys,
            #[cfg(feature = "ergohaven_rynk")]
            application_encoders: self.application_encoders,
            #[cfg(feature = "ergohaven_rynk")]
            application_key_coverage: self.application_key_coverage,
            #[cfg(feature = "ergohaven_rynk")]
            application_encoder_coverage: self.application_encoder_coverage,
            #[cfg(feature = "ergohaven_rynk")]
            application_names: self.application_names,
            #[cfg(feature = "ergohaven_rynk")]
            application_name_lengths: self.application_name_lengths,
            #[cfg(feature = "ergohaven_rynk")]
            application_name_coverage: self.application_name_coverage,
            #[cfg(feature = "ergohaven_rynk")]
            held_actions: self.held_actions,
            #[cfg(feature = "ergohaven_rynk")]
            held_encoder_actions: self.held_encoder_actions,
            layer_state: self.layer_state,
            layer_cache: self.layer_cache,
            encoder_layer_cache: self.encoder_layer_cache,
            touch_layer_cache: [[0u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
            layout_option: self.layout_option,
            #[cfg(feature = "host")]
            macros: self.macros,
            #[cfg(feature = "host")]
            macros_stored: self.macros_stored,
        }
    }
}

/// fills up the vector to its capacity
pub(crate) fn fill_vec<T: Default + Clone, const N: usize>(vector: &mut heapless::Vec<T, N>) {
    vector
        .resize(vector.capacity(), T::default())
        .expect("impossible error, as we resize to the capacity of the vector!");
}

/// KeyMap with hidden interior mutability.
///
/// Consumers use `&KeyMap` with plain method calls — no generics needed.
/// All const generic parameters are erased at construction time.
pub struct KeyMap<'a> {
    inner: RefCell<KeyMapInner<'a>>,
    // Auto-owned layer and whether a resolved action changed its ownership.
    pointing_auto_layer_handoff: core::cell::Cell<Option<(u8, bool)>>,
}

struct KeyMapInner<'a> {
    row: usize,
    col: usize,
    num_layer: usize,
    num_encoder: usize,
    num_touchpad: usize,
    #[cfg(feature = "ergohaven_rynk")]
    application: crate::application_layout::ApplicationLayout<'a>,
    /// Flat layer data: num_layer * row * col
    layers: &'a mut [KeyAction],
    /// Flat encoder data: num_layer * num_encoder (None if no encoders)
    encoders: Option<&'a mut [EncoderAction]>,
    /// Flat touchpad data: num_layer * num_touchpad
    touchpads: &'a mut [TouchAction],
    #[cfg(feature = "ergohaven_layer_cycling")]
    manual_layer_generation: u32,
    /// Per-layer activation state
    layer_state: &'a mut [bool],
    /// Layer cache for keys: row * col
    layer_cache: &'a mut [u8],
    /// Layer cache for encoders: num_encoder * 2
    encoder_layer_cache: &'a mut [u8],
    /// Layer cache for touchpad gestures: num_touchpad * TouchGesture::COUNT
    touch_layer_cache: &'a mut [u8],
    /// Behavior configuration
    behavior: &'a mut BehaviorConfig,
    /// Hand info: row * col (read-only)
    hand: &'a [Hand],
    /// Mouse button state
    mouse_buttons: u8,
    /// VIA/Vial layout options; persisted via `LayoutOption`
    layout_option: u32,
    macros: Macros<'a>,
    pointing_mouse_buttons: u8,
    /// Matrix state for vial lock
    #[cfg(feature = "host_lock")]
    matrix_state: MatrixState,
}

impl KeyMapInner<'_> {
    #[inline]
    fn layer_index(&self, layer: usize, row: usize, col: usize) -> usize {
        layer * self.row * self.col + row * self.col + col
    }

    #[inline]
    fn encoder_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_encoder + id
    }

    #[inline]
    fn cache_index(&self, row: usize, col: usize) -> usize {
        row * self.col + col
    }

    #[inline]
    fn encoder_cache_index(&self, id: usize, direction: usize) -> usize {
        id * 2 + direction
    }

    #[inline]
    fn touch_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_touchpad + id
    }

    #[inline]
    fn touch_cache_index(&self, id: usize, gesture: TouchGesture) -> usize {
        id * TouchGesture::COUNT + gesture as usize
    }
}

impl KeyMapInner<'_> {
    fn get_keymap_config(&self) -> (usize, usize, usize) {
        (self.row, self.col, self.num_layer)
    }

    fn get_default_layer(&self) -> u8 {
        self.behavior.default_layer
    }

    fn set_default_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid default layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        let before = self.get_activated_layer();
        self.behavior.default_layer = layer_num;
        let after = self.get_activated_layer();
        // With no layer key held, the activated layer follows the default; a
        // held layer masks the change and observers see nothing.
        if before != after {
            publish_event(LayerChangeEvent::new(after));
        }
    }

    fn get_action_at(&self, source: KeyboardEventSource, layer_num: usize) -> KeyAction {
        #[cfg(feature = "ergohaven_rynk")]
        if self.application.live() && layer_num < self.num_layer {
            match source {
                KeyboardEventSource::Key(pos) if (pos.row as usize) < self.row && (pos.col as usize) < self.col => {
                    return self.application.active_keys
                        [self.layer_index(layer_num, pos.row as usize, pos.col as usize)];
                }
                KeyboardEventSource::RotaryEncoder(pos) if (pos.id as usize) < self.num_encoder => {
                    let action = self.application.active_encoders[self.encoder_index(layer_num, pos.id as usize)];
                    return match pos.direction {
                        Direction::Clockwise => action.clockwise,
                        Direction::CounterClockwise => action.counter_clockwise,
                        Direction::None => KeyAction::No,
                    };
                }
                _ => {}
            }
        }
        self.get_default_action_at(source, layer_num)
    }

    fn get_default_action_at(&self, source: KeyboardEventSource, layer_num: usize) -> KeyAction {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    // Positions may come from remote split peers; never panic on them.
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return KeyAction::No;
                }
                self.layers[self.layer_index(layer_num, row, col)]
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                if let Some(encoders) = &self.encoders
                    && encoder_pos.direction != Direction::None
                {
                    let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                    if let Some(encoder_action) = encoders.get(idx) {
                        return match encoder_pos.direction {
                            Direction::Clockwise => encoder_action.clockwise,
                            Direction::CounterClockwise => encoder_action.counter_clockwise,
                            Direction::None => KeyAction::No,
                        };
                    }
                }
                KeyAction::No
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let id = touch_pos.id as usize;
                if id >= self.num_touchpad || layer_num >= self.num_layer {
                    return KeyAction::No;
                }
                self.touchpads[self.touch_index(layer_num, id)].get(touch_pos.gesture)
            }
            KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => KeyAction::No,
        }
    }

    fn set_action_at(&mut self, source: KeyboardEventSource, layer_num: usize, action: KeyAction) {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return;
                }
                let idx = self.layer_index(layer_num, row, col);
                self.layers[idx] = action;
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                if let Some(encoders) = &mut self.encoders
                    && let Some(encoder_action) = encoders.get_mut(idx)
                {
                    match encoder_pos.direction {
                        Direction::Clockwise => encoder_action.clockwise = action,
                        Direction::CounterClockwise => encoder_action.counter_clockwise = action,
                        Direction::None => {}
                    }
                }
            }
            KeyboardEventSource::Touch(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => {}
        }
    }

    fn get_action_with_layer_cache(&mut self, event: KeyboardEvent) -> KeyAction {
        #[cfg(feature = "ergohaven_rynk")]
        {
            self.application.expire();
            if !event.pressed {
                let cached = self.held_action_slot(event.source).and_then(|slot| *slot);
                if let Some(action) = cached {
                    return action;
                }
            }
        }
        if !event.pressed {
            let layer = self.replace_layer_cache(event.source, self.behavior.default_layer);
            return self.get_action_at(event.source, layer as usize);
        }

        for layer_idx in (0..self.num_layer).rev() {
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
                let action = self.get_action_at(event.source, layer_idx);
                if action == KeyAction::Transparent {
                    continue;
                }
                self.replace_layer_cache(event.source, layer_idx as u8);
                #[cfg(feature = "ergohaven_rynk")]
                if let Some(slot) = self.held_action_slot(event.source) {
                    *slot = Some(action);
                }
                return action;
            }
            if layer_idx as u8 == self.behavior.default_layer {
                break;
            }
        }

        // Keep release on the same transparent default-layer action as press.
        self.replace_layer_cache(event.source, self.behavior.default_layer);
        #[cfg(feature = "ergohaven_rynk")]
        if let Some(slot) = self.held_action_slot(event.source) {
            *slot = Some(KeyAction::No);
        }
        KeyAction::No
    }

    #[cfg(feature = "ergohaven_rynk")]
    fn held_action_slot(&mut self, source: KeyboardEventSource) -> Option<&mut Option<KeyAction>> {
        match source {
            KeyboardEventSource::Key(pos) if (pos.row as usize) < self.row && (pos.col as usize) < self.col => {
                let index = self.cache_index(pos.row as usize, pos.col as usize);
                self.application.held_keys.get_mut(index)
            }
            KeyboardEventSource::RotaryEncoder(pos)
                if pos.direction != Direction::None && (pos.id as usize) < self.num_encoder =>
            {
                let index = self.encoder_cache_index(pos.id as usize, pos.direction as usize);
                self.application.held_encoders.get_mut(index)
            }
            _ => None,
        }
    }

    fn get_activated_layer(&self) -> u8 {
        for layer_idx in (0..self.num_layer).rev() {
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
                return layer_idx as u8;
            }
        }
        self.behavior.default_layer
    }

    fn replace_layer_cache(&mut self, source: KeyboardEventSource, layer: u8) -> u8 {
        let default_layer = self.behavior.default_layer;
        let cache = match source {
            KeyboardEventSource::Key(key_pos) => {
                let ci = self.cache_index(key_pos.row as usize, key_pos.col as usize);
                self.layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = self.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                self.encoder_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = self.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                self.touch_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => None,
        };
        cache.map_or(default_layer, |cache| core::mem::replace(cache, layer))
    }

    fn update_fn_layer_state(&mut self) {
        if self.num_layer > 3 {
            self.layer_state[3] = self.layer_state[1] && self.layer_state[2];
            let layer = self.get_activated_layer();
            publish_event(LayerChangeEvent::new(layer));
        }
    }

    fn update_tri_layer(&mut self) {
        if let Some(ref tri_layer) = self.behavior.tri_layer {
            self.layer_state[tri_layer[2] as usize] =
                self.layer_state[tri_layer[0] as usize] && self.layer_state[tri_layer[1] as usize];
        }
        let layer = self.get_activated_layer();
        publish_event(LayerChangeEvent::new(layer));
    }

    fn activate_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        self.layer_state[layer_num as usize] = true;
        self.update_tri_layer();
    }

    fn deactivate_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        self.layer_state[layer_num as usize] = false;
        self.update_tri_layer();
    }

    fn toggle_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        self.layer_state[layer_num as usize] = !self.layer_state[layer_num as usize];
        self.update_tri_layer();
    }
}

// Keep `inner` borrows inside sync methods so no borrow crosses an await.

/// Whether a resolved layer action hands the named layer to manual control.
pub(crate) fn action_names_layer(action: Action, layer: u8) -> bool {
    match action {
        Action::LayerOn(target)
        | Action::LayerOnWithModifier(target, _)
        | Action::LayerOff(target)
        | Action::LayerToggle(target)
        | Action::LayerToggleOnly(target)
        | Action::OneShotLayer(target) => target == layer,
        Action::TriLayerLower => matches!(layer, 1 | 3),
        Action::TriLayerUpper => matches!(layer, 2 | 3),
        _ => false,
    }
}

impl<'a> KeyMap<'a> {
    /// Flatten [`KeymapData`] and build the `KeyMap`.
    ///
    /// This is the shared construction logic used by both `new` and `new_from_storage`.
    /// Uses `as_flattened_mut()` / `as_flattened()` (Rust 1.85+, no unsafe).
    fn build<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        let layers = data.keymap.as_mut_slice().as_flattened_mut().as_flattened_mut();
        let encoders = if NUM_ENCODER > 0 {
            Some(data.encoder_map.as_mut_slice().as_flattened_mut())
        } else {
            None
        };
        let layer_state = &mut data.layer_state;
        let layer_cache = data.layer_cache.as_mut_slice().as_flattened_mut();
        let encoder_layer_cache = data.encoder_layer_cache.as_mut_slice().as_flattened_mut();
        let touchpads = data.touch_map.as_mut_slice().as_flattened_mut();
        let touch_layer_cache = data.touch_layer_cache.as_mut_slice().as_flattened_mut();
        let hand = positional_config.hand.as_slice().as_flattened();
        #[cfg(feature = "host")]
        let macros = Macros::new(behavior.keyboard_macros, &mut data.macros, data.macros_stored);
        #[cfg(not(feature = "host"))]
        let macros = Macros::new(behavior.keyboard_macros, &mut [], false);

        #[cfg(feature = "ergohaven_rynk")]
        let (active_keys, staging_keys) = data.application_keys.split_at_mut(1);
        #[cfg(feature = "ergohaven_rynk")]
        let (active_encoders, staging_encoders) = data.application_encoders.split_at_mut(1);

        KeyMap {
            inner: RefCell::new(KeyMapInner {
                #[cfg(feature = "ergohaven_rynk")]
                application: crate::application_layout::ApplicationLayout {
                    active_keys: active_keys[0].as_flattened_mut().as_flattened_mut(),
                    staging_keys: staging_keys[0].as_flattened_mut().as_flattened_mut(),
                    active_encoders: active_encoders[0].as_flattened_mut(),
                    staging_encoders: staging_encoders[0].as_flattened_mut(),
                    key_coverage: data.application_key_coverage.as_flattened_mut().as_flattened_mut(),
                    encoder_coverage: data.application_encoder_coverage.as_flattened_mut(),
                    names: &mut data.application_names,
                    name_lengths: &mut data.application_name_lengths,
                    name_coverage: &mut data.application_name_coverage,
                    held_keys: data.held_actions.as_flattened_mut(),
                    held_encoders: data.held_encoder_actions.as_flattened_mut(),
                    revision: 0,
                    staging_revision: None,
                    deadline: None,
                    staging_deadline: None,
                },
                row: ROW,
                col: COL,
                num_layer: NUM_LAYER,
                num_encoder: NUM_ENCODER,
                num_touchpad: NUM_TOUCHPAD,
                layers,
                encoders,
                touchpads,
                layer_state,
                #[cfg(feature = "ergohaven_layer_cycling")]
                manual_layer_generation: 0,
                layer_cache,
                encoder_layer_cache,
                touch_layer_cache,
                behavior,
                hand,
                mouse_buttons: 0,
                layout_option: data.layout_option,
                macros,
                pointing_mouse_buttons: 0,
                #[cfg(feature = "host_lock")]
                matrix_state: MatrixState::new(ROW, COL),
            }),
            pointing_auto_layer_handoff: core::cell::Cell::new(None),
        }
    }

    /// Generic constructor — const generics stop here.
    pub async fn new<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);
        Self::build(data, behavior, positional_config)
    }

    #[cfg(all(feature = "storage", feature = "host"))]
    pub async fn new_from_storage<
        F: NorFlash,
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        storage: Option<&mut Storage<F>>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);

        // Read from storage BEFORE flattening (storage expects typed arrays).
        if let Some(storage) = storage {
            if storage.clear_layout {
                debug!("`clear_layout` is set, rewriting the items the compiled-in layout owns.");
                storage.write_layout(data, behavior).await;
            } else if storage.read_layout(data, behavior).await.is_err() {
                error!("Failed to read from storage, clearing...");
                storage.flash.erase_all().await.ok();
                reboot_keyboard();
            }
        }

        Self::build(data, behavior, positional_config)
    }

    pub(crate) fn get_action_with_layer_cache(&self, event: KeyboardEvent) -> KeyAction {
        self.inner.borrow_mut().get_action_with_layer_cache(event)
    }

    pub(crate) fn get_action_at(&self, source: KeyboardEventSource, layer: usize) -> KeyAction {
        self.inner.borrow().get_action_at(source, layer)
    }

    pub(crate) fn get_default_action_at(&self, source: KeyboardEventSource, layer: usize) -> KeyAction {
        self.inner.borrow().get_default_action_at(source, layer)
    }

    #[cfg(feature = "ergohaven_rynk")]
    pub(crate) fn application_supported(&self) -> bool {
        let inner = self.inner.borrow();
        inner.num_layer <= crate::application_layout::MAX_LAYERS
            && inner.row <= u8::MAX as usize
            && inner.col <= u8::MAX as usize
            && inner.num_encoder <= u8::MAX as usize
            && inner.layers.len() <= u16::MAX as usize
    }

    #[cfg(feature = "ergohaven_rynk")]
    pub(crate) fn with_application<R>(
        &self,
        f: impl FnOnce(&mut crate::application_layout::ApplicationLayout<'a>) -> R,
    ) -> R {
        f(&mut self.inner.borrow_mut().application)
    }

    #[cfg(feature = "ergohaven_rynk")]
    pub(crate) fn application_deadline(&self) -> Option<embassy_time::Instant> {
        self.inner.borrow().application.next_deadline()
    }

    #[cfg(feature = "ergohaven_rynk")]
    pub(crate) fn expire_application(&self) {
        self.inner.borrow_mut().application.expire();
    }

    /// The layer a held key came from. Combos and macros use the top active layer.
    pub(crate) fn pressed_layer(&self, source: KeyboardEventSource) -> u8 {
        let inner = self.inner.borrow();
        let cache = match source {
            KeyboardEventSource::Key(key_pos) => {
                let ci = inner.cache_index(key_pos.row as usize, key_pos.col as usize);
                inner.layer_cache.get(ci)
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = inner.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                inner.encoder_layer_cache.get(ci)
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = inner.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                inner.touch_layer_cache.get(ci)
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => None,
        };
        cache.copied().unwrap_or_else(|| inner.get_activated_layer())
    }

    /// Read the action currently bound to a `(layer, row, col)` position.
    ///
    /// This is the post-storage, post-Vial state — i.e. what the keyboard will
    /// actually emit when that key fires, not the compile-time default. Useful
    /// for accessory displays / status surfaces that want to mirror the live
    /// keymap.
    pub fn action_at_pos(&self, layer: usize, row: u8, col: u8) -> KeyAction {
        self.inner
            .borrow()
            .get_action_at(KeyboardEventSource::key_pos(col, row), layer)
    }

    /// Whether this layer has its own actions, without resolving transparency.
    /// Includes encoders and touch gestures so settings migrations retain user layers.
    pub fn layer_has_assignments(&self, layer: usize) -> bool {
        let inner = self.inner.borrow();
        if layer >= inner.num_layer {
            return false;
        }
        let assigned = |action: &KeyAction| !matches!(action, KeyAction::No | KeyAction::Transparent);
        let size = inner.row * inner.col;
        let start = layer * size;
        if inner.layers[start..start + size].iter().any(assigned) {
            return true;
        }
        if let Some(encoders) = inner.encoders.as_ref() {
            let start = layer * inner.num_encoder;
            if encoders[start..start + inner.num_encoder]
                .iter()
                .any(|encoder| assigned(&encoder.clockwise) || assigned(&encoder.counter_clockwise))
            {
                return true;
            }
        }
        let start = layer * inner.num_touchpad;
        inner.touchpads[start..start + inner.num_touchpad]
            .iter()
            .any(|touch| touch.actions.iter().any(assigned))
    }

    /// Active layer index (after layer-toggle/momentary updates).
    pub fn active_layer(&self) -> u8 {
        self.inner.borrow().get_activated_layer()
    }

    pub(crate) fn set_action_at(&self, source: KeyboardEventSource, layer: usize, action: KeyAction) {
        self.inner.borrow_mut().set_action_at(source, layer, action);
    }

    pub(crate) fn activate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().activate_layer(layer_num);
    }

    // The pointing processor arms only its own layer while deactivate-on-key
    // is enabled. A resolved MO runs synchronously here: ActionEvent delivery
    // alone does not let the subscriber run before the next key is resolved.
    pub(crate) fn arm_pointing_auto_layer_handoff(&self, layer: Option<u8>) {
        self.pointing_auto_layer_handoff.set(layer.map(|layer| (layer, false)));
    }

    pub(crate) fn pointing_auto_layer_handoff_changed(&self) -> bool {
        self.pointing_auto_layer_handoff
            .get()
            .is_some_and(|(_, changed)| changed)
    }

    pub(crate) fn process_pointing_auto_layer_handoff(&self, action: Action, pressed: bool) {
        let Some((layer, false)) = self.pointing_auto_layer_handoff.get() else {
            return;
        };
        let names_layer = action_names_layer(action, layer);
        if names_layer {
            // Manual ownership wins, even before its queued ActionEvent arrives.
            self.pointing_auto_layer_handoff.set(Some((layer, true)));
        } else if pressed && matches!(action, Action::LayerOn(_) | Action::LayerOnWithModifier(_, _)) {
            self.deactivate_layer_if_active(layer);
            self.pointing_auto_layer_handoff.set(Some((layer, true)));
        }
    }

    // Remember external deactivation even if manual code re-enables the layer
    // before the pointing subscriber gets its next scheduler turn.
    fn invalidate_inactive_pointing_layer(&self) {
        if let Some((layer, false)) = self.pointing_auto_layer_handoff.get() {
            if !self.is_layer_active(layer) {
                self.pointing_auto_layer_handoff.set(Some((layer, true)));
            }
        }
    }

    pub(crate) fn deactivate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().deactivate_layer(layer_num);
        self.invalidate_inactive_pointing_layer();
    }

    pub(crate) fn toggle_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().toggle_layer(layer_num);
        self.invalidate_inactive_pointing_layer();
    }

    /// Activate `layer_num` only if it is currently inactive.
    ///
    /// Returns `true` if this call performed the activation, `false` if the
    /// layer was already active (or the index is out of range). Folds the
    /// "check then activate" sequence into a single borrow so callers can't
    /// accidentally race against other layer mutations.
    pub fn activate_layer_if_inactive(&self, layer_num: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || inner.layer_state[idx] {
            return false;
        }
        inner.layer_state[idx] = true;
        inner.update_tri_layer();
        true
    }

    /// Symmetric counterpart to [`Self::activate_layer_if_inactive`]: only
    /// deactivates when the layer is currently active. Skips the
    /// `update_tri_layer` call (which would publish a `LayerChangeEvent`) when
    /// the layer is already inactive, avoiding a redundant event publish.
    pub fn deactivate_layer_if_active(&self, layer_num: u8) {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || !inner.layer_state[idx] {
            return;
        }
        inner.layer_state[idx] = false;
        inner.update_tri_layer();
        drop(inner);
        self.invalidate_inactive_pointing_layer();
    }

    pub(crate) fn auto_mouse_layer_configs(
        &self,
    ) -> heapless::Vec<crate::config::AutoMouseLayerConfig, { crate::AUTO_MOUSE_LAYER_MAX_NUM }> {
        self.inner.borrow().behavior.auto_mouse_layer.clone()
    }

    /// Whether `layer_num` is set in the layer mask.
    ///
    /// Unlike [`Self::active_layer`] (which returns only the topmost), this
    /// reports each layer individually.
    pub(crate) fn is_layer_active(&self, layer_num: u8) -> bool {
        let inner = self.inner.borrow();
        let idx = layer_num as usize;
        idx < inner.num_layer && inner.layer_state[idx]
    }

    pub(crate) fn num_layer(&self) -> usize {
        self.inner.borrow().num_layer
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    pub(crate) fn manual_layer_generation(&self) -> u32 {
        self.inner.borrow().manual_layer_generation
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    pub(crate) fn cycle_layer(&self, forward: bool, source: KeyboardEventSource) -> bool {
        let mut inner = self.inner.borrow_mut();
        let current = inner.get_activated_layer() as usize;
        let count = inner.num_layer.min(16);
        if current >= count {
            return false;
        }
        let default = inner.behavior.default_layer as usize;
        for step in 1..=count {
            let next = if forward {
                (current + step) % count
            } else {
                (current + count - step) % count
            };
            // RMK resolves no bindings below the saved default layer.
            if next < default {
                continue;
            }
            if source.is_physical() {
                let action = [next, default]
                    .into_iter()
                    .map(|layer| inner.get_action_at(source, layer))
                    .find(|action| *action != KeyAction::Transparent)
                    .unwrap_or(KeyAction::No);
                if matches!(action, KeyAction::No | KeyAction::Single(rmk_types::action::Action::No)) {
                    continue;
                }
            }
            inner.layer_state.fill(false);
            if next != default {
                inner.layer_state[next] = true;
            }
            inner.manual_layer_generation = inner.manual_layer_generation.wrapping_add(1);
            self.pointing_auto_layer_handoff.set(None);
            inner.update_tri_layer();
            return true;
        }
        false
    }

    pub(crate) fn get_activated_layer(&self) -> u8 {
        self.inner.borrow().get_activated_layer()
    }

    pub(crate) fn get_default_layer(&self) -> u8 {
        self.inner.borrow().get_default_layer()
    }

    pub(crate) fn set_default_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_default_layer(layer_num);
    }

    pub(crate) fn layout_option(&self) -> u32 {
        self.inner.borrow().layout_option
    }

    pub(crate) fn set_layout_option(&self, layout_option: u32) {
        self.inner.borrow_mut().layout_option = layout_option;
    }

    pub(crate) fn magic_config(&self) -> MagicConfig {
        self.inner.borrow().behavior.magic
    }

    pub(crate) fn set_magic_config(&self, magic: MagicConfig) {
        self.inner.borrow_mut().behavior.magic = magic;
    }

    /// The behavior config as one storage item; taken after a RAM change so the
    /// next writer's snapshot includes it.
    #[cfg(feature = "storage")]
    pub(crate) fn behavior_snapshot(&self) -> crate::storage::BehaviorConfig {
        (&*self.inner.borrow().behavior).into()
    }

    pub(crate) fn update_fn_layer_state(&self) {
        self.inner.borrow_mut().update_fn_layer_state();
    }

    pub(crate) fn get_keymap_config(&self) -> (usize, usize, usize) {
        self.inner.borrow().get_keymap_config()
    }

    pub(crate) fn hand_at(&self, row: usize, col: usize) -> Hand {
        let inner = self.inner.borrow();
        let idx = inner.cache_index(row, col);
        if idx < inner.hand.len() {
            inner.hand[idx]
        } else {
            Hand::Unknown
        }
    }

    pub(crate) fn combo_timeout(&self) -> Duration {
        self.inner.borrow().behavior.combo.timeout
    }

    pub(crate) fn combo_prior_idle_time(&self) -> Option<Duration> {
        self.inner.borrow().behavior.combo.prior_idle_time
    }

    pub(crate) fn one_shot_timeout(&self) -> Duration {
        self.inner.borrow().behavior.one_shot.timeout
    }

    pub(crate) fn one_shot_modifiers_config(&self) -> OneShotModifiersConfig {
        self.inner.borrow().behavior.one_shot_modifiers
    }

    pub(crate) fn tap_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_interval
    }

    pub(crate) fn tap_capslock_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_capslock_interval
    }

    pub(crate) fn morse_enable_flow_tap(&self) -> bool {
        let inner = self.inner.borrow();
        inner
            .behavior
            .morse
            .default_profile
            .enable_flow_tap()
            .unwrap_or(inner.behavior.morse.enable_flow_tap)
    }

    pub(crate) fn morse_prior_idle_time(&self) -> Duration {
        self.inner.borrow().behavior.morse.prior_idle_time
    }

    pub(crate) fn morse_default_profile(&self) -> MorseProfile {
        self.inner.borrow().behavior.morse.default_profile
    }

    /// The Vial profile resolver exposes raw optional fields, not merged defaults.
    #[cfg(feature = "vial")]
    pub(crate) fn morse_profile_resolution(&self, idx: u8) -> (MorseProfile, MorseProfile, bool, u16) {
        let resolved = self.morse_profile(idx);
        let inner = self.inner.borrow();
        let morse = &inner.behavior.morse;
        (
            resolved,
            morse.default_profile,
            morse.profiles.get(idx as usize).is_some(),
            morse.profiles.len() as u16,
        )
    }

    /// Resolve a per-key morse profile by its table index: the table entry if
    /// present, otherwise the user-configured default profile. Fields left
    /// `None` by the resolved profile are still filled in per-field by the
    /// callers (default profile, then hardcoded fallbacks).
    pub(crate) fn morse_profile(&self, idx: u8) -> MorseProfile {
        let inner = self.inner.borrow();
        let morse = &inner.behavior.morse;
        morse
            .profiles
            .get(idx as usize)
            .copied()
            .unwrap_or(morse.default_profile)
    }

    pub(crate) fn mouse_key_config(&self) -> MouseKeyConfig {
        self.inner.borrow().behavior.mouse_key
    }

    pub(crate) fn forks_is_empty(&self) -> bool {
        self.inner.borrow().behavior.fork.forks.is_empty()
    }

    pub(crate) fn morses_len(&self) -> usize {
        self.inner.borrow().behavior.morse.morses.len()
    }

    pub(crate) fn set_combo_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.combo.timeout = timeout;
    }

    pub(crate) fn set_one_shot_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.one_shot.timeout = timeout;
    }

    pub(crate) fn set_tap_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_interval = interval;
    }

    pub(crate) fn set_tap_capslock_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_capslock_interval = interval;
    }

    pub(crate) fn set_morse_default_profile(&self, profile: MorseProfile) {
        self.inner.borrow_mut().behavior.morse.default_profile = profile;
    }

    pub(crate) fn set_morse_prior_idle_time(&self, time: Duration) {
        self.inner.borrow_mut().behavior.morse.prior_idle_time = time;
    }

    pub(crate) fn get_morse(&self, idx: usize) -> Option<Morse> {
        self.inner.borrow().behavior.morse.morses.get(idx).cloned()
    }

    pub(crate) fn with_morse_mut<R>(&self, idx: usize, f: impl FnOnce(&mut Morse) -> R) -> Option<R> {
        self.inner.borrow_mut().behavior.morse.morses.get_mut(idx).map(f)
    }

    pub(crate) fn with_forks<R>(&self, f: impl FnOnce(&[Fork]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.fork.forks)
    }

    pub(crate) fn with_forks_mut<R>(&self, f: impl FnOnce(&mut [Fork]) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        f(&mut inner.behavior.fork.forks)
    }

    pub(crate) fn with_combos<R>(&self, f: impl FnOnce(&[Option<Combo>]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.combo.combos)
    }

    pub(crate) fn with_combos_mut<R>(&self, f: impl FnOnce(&mut [Option<Combo>]) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        f(&mut inner.behavior.combo.combos)
    }

    pub(crate) fn macros<R>(&self, f: impl FnOnce(&mut Macros<'a>) -> R) -> R {
        f(&mut self.inner.borrow_mut().macros)
    }

    pub(crate) fn mouse_buttons(&self) -> u8 {
        let inner = self.inner.borrow();
        inner.mouse_buttons | inner.pointing_mouse_buttons
    }

    pub(crate) fn set_mouse_buttons(&self, buttons: u8) {
        self.inner.borrow_mut().mouse_buttons = buttons;
    }

    #[cfg(feature = "split")]
    pub(crate) fn set_pointing_mouse_buttons(&self, buttons: u8) {
        self.inner.borrow_mut().pointing_mouse_buttons = buttons;
    }

    pub(crate) fn get_action_by_flat_index(&self, index: usize) -> KeyAction {
        let inner = self.inner.borrow();
        if index < inner.layers.len() {
            inner.layers[index]
        } else {
            KeyAction::No
        }
    }

    pub(crate) fn num_encoders(&self) -> usize {
        self.inner.borrow().num_encoder
    }

    pub(crate) fn get_encoder_action(&self, layer: usize, id: usize) -> Option<EncoderAction> {
        let inner = self.inner.borrow();
        inner.encoders.as_ref().and_then(|encoders| {
            let idx = inner.encoder_index(layer, id);
            encoders.get(idx).copied()
        })
    }

    pub(crate) fn set_encoder_clockwise(&self, layer: usize, id: usize, action: KeyAction) -> Option<EncoderAction> {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(encoders) = &mut inner.encoders
            && let Some(encoder_action) = encoders.get_mut(idx)
        {
            encoder_action.clockwise = action;
            return Some(*encoder_action);
        }
        None
    }

    pub(crate) fn set_encoder_counter_clockwise(
        &self,
        layer: usize,
        id: usize,
        action: KeyAction,
    ) -> Option<EncoderAction> {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(encoders) = &mut inner.encoders
            && let Some(encoder_action) = encoders.get_mut(idx)
        {
            encoder_action.counter_clockwise = action;
            return Some(*encoder_action);
        }
        None
    }

    /// Write both directions of an encoder under one borrow. Returns `false`
    /// if the slot is out of range.
    pub(crate) fn set_encoder(&self, layer: usize, id: usize, action: EncoderAction) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(encoders) = &mut inner.encoders
            && let Some(slot) = encoders.get_mut(idx)
        {
            *slot = action;
            return true;
        }
        false
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn update_matrix_state(&self, event: &KeyboardEvent) {
        self.inner.borrow_mut().matrix_state.update(event);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_state(&self, target: &mut [u8]) {
        self.inner.borrow().matrix_state.read_all(target);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_key(&self, row: u8, col: u8) -> bool {
        self.inner.borrow().matrix_state.read(row, col)
    }
}

#[cfg(test)]
mod test {
    use crate::k;

    #[test]
    fn is_layer_active_reports_individual_layer_state() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 4>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]], [[k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Layer 0 is the default but not explicitly set in the mask.
        assert!(!keymap.is_layer_active(0));
        assert!(!keymap.is_layer_active(3));
        // Out-of-range returns false (no panic).
        assert!(!keymap.is_layer_active(99));

        assert!(keymap.activate_layer_if_inactive(2));
        assert!(keymap.is_layer_active(2));
        assert!(!keymap.is_layer_active(1));
        assert!(!keymap.is_layer_active(3));
        assert!(!keymap.activate_layer_if_inactive(2));

        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));
        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));

        // Mirrors the auto-mouse Either3::Third guard.
        assert!(keymap.activate_layer_if_inactive(2));
        let self_activated = true;
        assert!(!(self_activated && !keymap.is_layer_active(2)));
        keymap.deactivate_layer_if_active(2);
        assert!(self_activated && !keymap.is_layer_active(2));
    }

    #[test]
    fn out_of_range_positions_do_not_panic_or_wrap() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEventSource;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Positive control: a valid position resolves normally.
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 0), k!(A));

        // Out-of-range col and layer read as No instead of panicking.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(1, 0), 0),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 2),
            KeyAction::No
        );

        // Out-of-range row: the flat index would wrap into layer 1's [0][0],
        // which holds B. The bounds check must return No, not the wrapped action.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 1), 0),
            KeyAction::No
        );

        // Out-of-range writes are dropped without panicking or corrupting
        // the wrapped slot.
        keymap.set_action_at(KeyboardEventSource::key_pos(0, 1), 0, k!(C));
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 1), k!(B));
    }

    #[test]
    fn out_of_range_events_do_not_panic_in_layer_cache() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEvent;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Press and release at an out-of-range col: the flat cache index would
        // be out of bounds. Both directions must resolve to No without panicking.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, true)),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, false)),
            KeyAction::No
        );

        // The cache entry for the valid position is untouched by the
        // out-of-range events.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, true)),
            k!(A)
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, false)),
            k!(A)
        );
    }
}
