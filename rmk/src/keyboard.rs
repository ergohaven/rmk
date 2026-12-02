use core::fmt::Debug;

use embassy_futures::yield_now;
#[cfg(feature = "_ble")]
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use heapless::Vec;
use rmk_types::action::{Action, KeyAction, KeyboardAction};
use rmk_types::fork::StateBits;
use rmk_types::keyboard_macros::MacroOp;
use rmk_types::keycode::{ConsumerKey, HidKeyCode, KeyCode, SpecialKey, SystemControlKey, from_ascii};
use rmk_types::led_indicator::LedIndicator;
use rmk_types::modifier::ModifierCombination;
use rmk_types::morse::{MorseMode, MorsePattern, TAP};
use rmk_types::mouse_button::MouseButtons;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};

#[cfg(feature = "_ble")]
use crate::ble::sleep::report_activity;
use crate::channel::send_hid_report;
use crate::core_traits::Runnable;
use crate::event::{
    ActionEvent, KeyboardEvent, KeyboardEventSource, ModifierEvent, SubscribableEvent, publish_event,
    publish_event_async,
};
use crate::hid::{KeyboardReport, Report};
use crate::keyboard::combo::Combo;
use crate::keyboard::fork::{ActiveFork, ForkSwap};
use crate::keyboard::held_buffer::{HeldBuffer, HeldKey, KeyState};
use crate::keyboard::mouse::{MouseAction, MouseState};
use crate::keyboard::oneshot::OneShotState;
use crate::keymap::KeyMap;
use crate::{COMBO_MAX_NUM, FORK_MAX_NUM, boot};

pub(crate) mod auto_mouse_layer;
pub mod combo;
#[cfg(feature = "ergohaven_delayed_english")]
mod english_fallback;
pub(crate) mod fork;
pub(crate) mod held_buffer;
pub(crate) mod macros;
pub(crate) mod morse;
pub(crate) mod mouse;
pub(crate) mod oneshot;
#[cfg(feature = "ergohaven_language_helpers")]
mod ruen;
#[cfg(feature = "steno")]
pub(crate) mod steno;

use crate::keymap::HOLD_BUFFER_SIZE;
use crate::magic::MagicAction;

const MACOS_LAYOUT_CONTROL_LEAD_MS: u64 = 20;
const MACOS_LAYOUT_CHORD_HOLD_MS: u64 = 20;
const MACOS_LAYOUT_SPACE_RELEASE_MS: u64 = 10;

// Timestamp of the last key action, the value is the number of seconds since the boot
#[cfg(feature = "_ble")]
pub(crate) static LAST_KEY_TIMESTAMP: Signal<crate::RawMutex, u32> = Signal::new();

#[cfg(all(test, feature = "split"))]
mod touch_hold_report_tests {
    use super::*;
    use crate::channel::USB_REPORT_CHANNEL;
    use crate::config::{BehaviorConfig, PositionalConfig};
    use crate::keymap::KeymapData;

    #[test]
    fn keyboard_mouse_reports_preserve_touch_hold_and_its_own_buttons() {
        crate::test_support::test_block_on(async {
            let mut data = KeymapData::<1, 1, 1>::new([[[crate::k!(A)]]]);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            USB_REPORT_CHANNEL.clear();
            keymap.set_pointing_mouse_buttons(1);
            for (key, pressed, expected) in [
                (HidKeyCode::MouseBtn1, true, 1),
                (HidKeyCode::MouseBtn1, false, 1),
                (HidKeyCode::MouseBtn2, true, 3),
                (HidKeyCode::MouseBtn2, false, 1),
            ] {
                keyboard
                    .process_action_mouse(key, KeyboardEvent::key(0, 0, pressed))
                    .await;
                let Report::MouseReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                    panic!("expected keyboard mouse report");
                };
                assert_eq!(report.buttons, expected);
            }
        });
    }
}

/// Led states for the keyboard hid report (its value is received by by the light service in a hid report)
/// LedIndicator type would be nicer, but that does not have const expr constructor
pub(crate) static LOCK_LED_STATES: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0u8);

/// Read the current host-driven lock LED state as a typed [`LedIndicator`].
///
/// Updated by `run_led_reader` whenever the host sends a SET_REPORT for LEDs;
/// host services read it synchronously instead of subscribing to
/// [`LedIndicatorEvent`](crate::event::LedIndicatorEvent).
pub(crate) fn current_led_indicator() -> LedIndicator {
    LedIndicator::from_bits(LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed))
}

/// State machine for Caps Word
#[derive(Debug, Default)]
enum CapsWordState {
    /// Caps Word is activated (but may have timed out thus becoming inactive)
    Activated {
        /// Time since last key press
        timer: Instant,
        /// Whether the current key should be shifted
        shift_current: bool,
    },
    /// Caps Word is deactivated
    #[default]
    Deactivated,
}

impl CapsWordState {
    /// Caps Word timeout duration
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Activate Caps Word
    fn activate(&mut self) {
        *self = CapsWordState::Activated {
            timer: Instant::now(),
            shift_current: false,
        };
    }

    /// Deactivate Caps Word
    fn deactivate(&mut self) {
        *self = CapsWordState::Deactivated;
    }

    /// Toggle Caps Word
    fn toggle(&mut self) {
        if self.is_active() {
            self.deactivate();
        } else {
            self.activate();
        }
    }

    /// Return whether Caps Word is active (and has not timed out)
    fn is_active(&self) -> bool {
        if let CapsWordState::Activated { timer, .. } = self {
            timer.elapsed() < Self::TIMEOUT
        } else {
            false
        }
    }

    /// Return whether the current key pressed is to be shifted
    fn is_shift_current(&self) -> bool {
        if let CapsWordState::Activated { shift_current, .. } = self {
            *shift_current
        } else {
            false
        }
    }

    /// Check whether to shift the given key, and update the state accordingly
    ///
    /// Note that this function does not check the CapsWord key itself.
    fn check(&mut self, key: HidKeyCode) {
        if let CapsWordState::Activated { timer, shift_current } = self {
            if key.is_caps_word_continue_key() && timer.elapsed() < Self::TIMEOUT {
                *timer = Instant::now();
                *shift_current = key.is_caps_word_shifted_key();
            } else {
                self.deactivate();
            }
        }
    }
}

impl Runnable for Keyboard<'_> {
    /// Main keyboard processing task, it receives input devices result, processes keys.
    /// The report is sent using `send_report`.
    async fn run(&mut self) -> ! {
        #[cfg(feature = "split")]
        let mut pointing_key_due = Instant::now();
        loop {
            #[cfg(feature = "ergohaven_rynk")]
            self.keymap.expire_application();
            #[cfg(feature = "ergohaven_window_switching")]
            self.expire_window_switch().await;
            // Wait for the next event, but wake up at the earliest pending deadline.
            // `with_deadline` polls the subscriber first, so a queued event is handled first.
            let deadline = self.next_deadline();
            #[cfg(feature = "ergohaven_window_switching")]
            let next = embassy_futures::select::select(
                self.window_layer_subscriber.next_message_pure(),
                self.keyboard_event_subscriber.next_message_pure(),
            );
            #[cfg(not(feature = "ergohaven_window_switching"))]
            let next = self.keyboard_event_subscriber.next_message_pure();
            #[cfg(feature = "split")]
            let pointing_key = self.pointing_key;
            #[cfg(feature = "split")]
            let next = async {
                use embassy_futures::select::{Either, select};

                let tap = async {
                    if Instant::now() < pointing_key_due {
                        Timer::at(pointing_key_due).await;
                    }
                    if pointing_key.is_some() {
                        None
                    } else {
                        Some(crate::channel::POINTING_KEY_TAPS.receive().await)
                    }
                };
                if pointing_key.is_some() {
                    // Release a due arrow before emitting another key's report.
                    match select(tap, next).await {
                        Either::First(tap) => Either::Second(tap),
                        Either::Second(event) => Either::First(event),
                    }
                } else {
                    select(next, tap).await
                }
            };
            #[cfg(feature = "ergohaven_rynk")]
            let next = async {
                match embassy_futures::select::select(crate::application_layout::CHANGED.wait(), next).await {
                    embassy_futures::select::Either::First(()) => None,
                    embassy_futures::select::Either::Second(event) => Some(event),
                }
            };
            let event = match deadline {
                Some(deadline) => with_deadline(deadline, next).await.ok(),
                None => Some(next.await),
            };
            #[cfg(feature = "ergohaven_rynk")]
            let event = event.flatten();
            #[cfg(feature = "split")]
            let event = match event {
                Some(embassy_futures::select::Either::First(event)) => Some(event),
                Some(embassy_futures::select::Either::Second(key)) => {
                    // Add the arrow to the report without changing typing state
                    // or notifying the pointing auto-layer of a key action.
                    self.pointing_key = key;
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                    pointing_key_due = Instant::now() + Duration::from_millis(5);
                    continue;
                }
                None => None,
            };
            match event {
                #[cfg(feature = "ergohaven_window_switching")]
                Some(embassy_futures::select::Either::First(_)) => self.cancel_window_switch().await,
                #[cfg(feature = "ergohaven_window_switching")]
                Some(embassy_futures::select::Either::Second(event)) => self.process_inner(event).await,
                #[cfg(not(feature = "ergohaven_window_switching"))]
                Some(event) => self.process_inner(event).await,
                None => self.fire_expired().await,
            }
        }
    }
}

pub struct Keyboard<'a> {
    /// Keymap
    pub(crate) keymap: &'a KeyMap<'a>,

    /// Keyboard event subscriber - single instance to receive all keyboard events
    keyboard_event_subscriber: embassy_sync::pubsub::Subscriber<
        'static,
        crate::RawMutex,
        KeyboardEvent,
        { crate::KEYBOARD_EVENT_CHANNEL_SIZE },
        { crate::KEYBOARD_EVENT_SUB_SIZE },
        { crate::KEYBOARD_EVENT_PUB_SIZE },
    >,

    /// Buffered held keys
    pub held_buffer: HeldBuffer,

    /// Record the timestamp of last **simple key** press.
    /// It's used in tap-hold prior-idle-time check.
    last_press_time: Instant,

    /// stores the last KeyCode executed, to be repeated if the repeat key os pressed
    /// Used in repeat-key
    last_key_code: HidKeyCode,

    /// Oneshot Layer state
    osl_state: OneShotState<u8>,

    /// Expiry deadline while the oneshot layer is armed (`Single`)
    osl_deadline: Option<Instant>,

    /// Oneshot Modifier state
    osm_state: OneShotState<ModifierCombination>,

    /// Expiry deadline while the oneshot modifiers are armed (`Single`)
    osm_deadline: Option<Instant>,

    /// Caps Word state machine
    caps_word: CapsWordState,

    /// When the next macro op may run.
    macro_due: Instant,

    /// The real state before fork activations is stored here
    fork_states: [Option<ActiveFork>; FORK_MAX_NUM], // chosen replacement key of the currently triggered forks and the related modifier suppression
    fork_keep_mask: ModifierCombination, // aggregate here the explicit modifiers pressed since the last fork activations

    /// Current registered keys, ordered by the press time
    registered: Vec<RegisteredKey, 16>,

    #[cfg(feature = "split")]
    pointing_key: Option<HidKeyCode>,

    /// Mouse state (report, acceleration, repeat counters, repeat deadlines)
    mouse: MouseState,

    /// Internal media report buf
    media_report: MediaKeyboardReport,

    /// Internal system control report buf
    system_control_report: SystemControlReport,

    /// Used for temporarily disabling combos
    combo_on: bool,

    #[cfg(feature = "ergohaven_window_switching")]
    window_switch: Option<(ModifierCombination, Instant)>,
    #[cfg(feature = "ergohaven_window_switching")]
    window_layer_subscriber: <crate::event::LayerChangeEvent as SubscribableEvent>::Subscriber,
    #[cfg(feature = "ergohaven_language_helpers")]
    ruen: ruen::LanguageHelpers,

    /// Firmware-native EN/RU punctuation state.
    #[cfg(feature = "universal_symbols")]
    universal_symbols: crate::universal_symbols::State,
    #[cfg(feature = "ergohaven_delayed_english")]
    english_fallback: Option<Instant>,

    /// Plover HID stenography chord accumulator
    #[cfg(feature = "steno")]
    steno: crate::keyboard::steno::StenoChord,

    /// Passkey entry state for BLE pairing
    #[cfg(feature = "passkey_entry")]
    passkey_entry_state: crate::ble::passkey::PasskeyEntryState,
}

impl<'a> Keyboard<'a> {
    pub fn new(keymap: &'a KeyMap<'a>) -> Self {
        Keyboard {
            keymap,
            keyboard_event_subscriber: KeyboardEvent::subscriber(),
            last_press_time: Instant::now(),
            osl_state: OneShotState::default(),
            osl_deadline: None,
            osm_state: OneShotState::default(),
            osm_deadline: None,
            caps_word: CapsWordState::default(),
            macro_due: Instant::from_ticks(0),
            fork_states: [None; FORK_MAX_NUM],
            fork_keep_mask: ModifierCombination::default(),
            held_buffer: HeldBuffer::new(),
            registered: Vec::new(),
            #[cfg(feature = "split")]
            pointing_key: None,
            mouse: MouseState::new(),
            media_report: MediaKeyboardReport { usage_id: 0 },
            system_control_report: SystemControlReport { usage_id: 0 },
            last_key_code: HidKeyCode::No,
            combo_on: true,
            #[cfg(feature = "ergohaven_window_switching")]
            window_switch: None,
            #[cfg(feature = "ergohaven_window_switching")]
            window_layer_subscriber: crate::event::LayerChangeEvent::subscriber(),
            #[cfg(feature = "universal_symbols")]
            universal_symbols: crate::universal_symbols::State::default(),
            #[cfg(feature = "ergohaven_delayed_english")]
            english_fallback: None,
            #[cfg(feature = "ergohaven_language_helpers")]
            ruen: ruen::LanguageHelpers::default(),
            #[cfg(feature = "steno")]
            steno: crate::keyboard::steno::StenoChord::new(),
            #[cfg(feature = "passkey_entry")]
            passkey_entry_state: crate::ble::passkey::PasskeyEntryState::new(),
        }
    }

    /// Send a keyboard report to the host.
    async fn send_report(&self, mut report: Report) {
        // Do not report keypresses to Host in passkey mode
        #[cfg(feature = "passkey_entry")]
        if self.passkey_entry_state.is_active() {
            return;
        }

        if let Report::MouseReport(mouse) = &mut report {
            mouse.buttons |= self.keymap.mouse_buttons();
        }
        send_hid_report(report).await;
    }

    /// A copy of the buffered key that times out first: a combo key waiting for
    /// its partners, or a morse key waiting out its timeout.
    pub fn next_buffered_key(&self) -> Option<HeldKey> {
        self.held_buffer.next_timeout(|k| {
            matches!(k.state, KeyState::WaitingCombo)
                || (k.action.is_morse()
                    && matches!(
                        k.state,
                        KeyState::Pressed(_) | KeyState::Released(_) | KeyState::EarlyFired(_)
                    ))
        })
    }

    /// The earliest time `run()` must wake up. Every deadline returned here has to be
    /// cleared or moved forward by `fire_expired`, otherwise `run()` busy-loops on it.
    fn next_deadline(&self) -> Option<Instant> {
        let buffered = self.next_buffered_key().map(|k| k.timeout_time);
        // A buffered key may still use the one-shot it was pressed under, so the
        // one-shot can only expire when the buffer is empty.
        let one_shot = if buffered.is_some() {
            None
        } else {
            [self.osm_deadline, self.osl_deadline].into_iter().flatten().min()
        };
        [
            one_shot,
            buffered,
            #[cfg(feature = "ergohaven_rynk")]
            self.keymap.application_deadline(),
            #[cfg(feature = "ergohaven_window_switching")]
            self.window_switch.map(|(_, deadline)| deadline),
            self.mouse.next_deadline(),
            #[cfg(feature = "ergohaven_delayed_english")]
            self.english_fallback,
            self.keymap.macros(|m| m.is_playing()).then_some(self.macro_due),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Handle every deadline that is due. Each step checks its own deadline, so
    /// calling this too early does nothing.
    async fn fire_expired(&mut self) {
        #[cfg(feature = "ergohaven_window_switching")]
        self.expire_window_switch().await;
        #[cfg(feature = "ergohaven_delayed_english")]
        self.expire_english_fallback().await;
        match self.next_buffered_key() {
            // `next_deadline` hides the one-shot while a key is buffered, so at most
            // one of these two can be due.
            Some(key) => self.fire_buffered_key_timeout(key).await,
            None => self.fire_oneshot_timeout().await,
        }
        self.fire_mouse_repeat().await;
        self.fire_macro().await;
    }

    #[cfg(feature = "ergohaven_window_switching")]
    async fn expire_window_switch(&mut self) {
        if self
            .window_switch
            .is_some_and(|(_, deadline)| deadline <= Instant::now())
        {
            self.cancel_window_switch().await;
        }
    }

    #[cfg(feature = "ergohaven_window_switching")]
    async fn cancel_window_switch(&mut self) {
        if self.window_switch.take().is_some() {
            self.registered.retain(|entry| !entry.window_switch_key);
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }
    }

    /// Resolve `key` if its timeout has passed: dispatch the combo it waits on, or
    /// hand it to the morse timeout. Only one key per call, so `run()` can handle a
    /// queued event before the next timeout.
    async fn fire_buffered_key_timeout(&mut self, key: HeldKey) {
        if key.timeout_time > Instant::now() {
            return;
        }
        match key.state {
            KeyState::WaitingCombo => {
                debug!("[Combo] Timeout, dispatch combo");
                // A timeout is not an interrupting key press: only a delayed
                // combo containing this key may fire.
                let mut timeout_event = key.event;
                timeout_event.pressed = false;
                self.trigger_delayed_combo(&key.action, timeout_event).await;

                if let Some(key) = self
                    .held_buffer
                    .remove_if(|k| k.event.source == key.event.source && k.state == KeyState::WaitingCombo)
                {
                    self.keymap.with_combos_mut(|combos| {
                        combos
                            .iter_mut()
                            .flatten()
                            .filter(|combo| !combo.is_triggered() && combo.config.contains(&key.action))
                            .for_each(Combo::reset);
                    });
                    self.process_key_action(&key.action, key.event, key.press_time).await;
                }
            }
            _ => {
                debug!("Buffered morse key timeout");
                self.handle_morse_timeout(&key).await;
            }
        }
    }

    /// Process an input source's press or release.
    pub async fn process_inner(&mut self, event: KeyboardEvent) {
        #[cfg(feature = "ergohaven_delayed_english")]
        self.expire_english_fallback().await;
        // Check for mode transitions (e.g., entering/exiting passkey entry)
        #[cfg(feature = "passkey_entry")]
        self.passkey_entry_state.check_mode_transition();

        #[cfg(feature = "host_lock")]
        self.keymap.update_matrix_state(&event);

        // Report activity for sleep management
        #[cfg(feature = "_ble")]
        report_activity();

        if let KeyboardEventSource::KeyCode(keycode) = event.source {
            self.process_key_action_normal(Action::Key(KeyCode::Hid(keycode)), event)
                .await;
            return;
        }

        // Capture the event time once per event and thread it through.
        let event_time = Instant::now();

        // Process key
        let key_action = self.keymap.get_action_with_layer_cache(event);
        if !self.combo_on || self.process_combo(&key_action, event, event_time).await {
            self.process_key_action(&key_action, event, event_time).await
        }
    }

    async fn process_key_action(&mut self, key_action: &KeyAction, event: KeyboardEvent, event_time: Instant) {
        // First, make the decision for current key and held keys
        let (decision_for_current_key, decisions) = self.make_decisions_for_keys(key_action, event);

        // Clean up early-fired keys that belong to a different position — their tap was already sent,
        // so they should not linger in the buffer when new events arrive.
        // Keys at the same position are kept to allow hold_after_tap on re-press.
        self.held_buffer
            .keys
            .retain(|k| !matches!(k.state, KeyState::EarlyFired(_)) || k.event.source == event.source);

        // Fire held keys if needed
        let (keyboard_state_updated, updated_decision_for_cur_key) =
            self.fire_held_keys(decision_for_current_key, decisions).await;

        // Process current key action after all held keys are resolved
        let key_action = if updated_decision_for_cur_key != KeyBehaviorDecision::Buffer
            && keyboard_state_updated
            && event.source.is_physical()
        {
            // The key_action needs to be updated due to the morse key might be triggered
            &self.keymap.get_action_with_layer_cache(event)
        } else {
            key_action
        };
        match updated_decision_for_cur_key {
            KeyBehaviorDecision::CleanBuffer | KeyBehaviorDecision::Release => {
                debug!("Clean buffer, then process current key normally");
                self.process_key_action_inner(key_action, event, event_time).await
            }
            KeyBehaviorDecision::Buffer => {
                debug!("Current key is buffered");
                if key_action.is_morse() {
                    // A morse key may already have an entry here, and the morse press path
                    // continues that pattern. Pushing would leave two entries for one key.
                    self.process_key_action_morse(key_action, event, event_time).await;
                } else {
                    self.held_buffer.push(HeldKey::new(
                        event,
                        *key_action,
                        KeyState::Pressed(MorsePattern::default()),
                        event_time,
                        event_time,
                    ));
                }
            }
            KeyBehaviorDecision::Ignore => {
                debug!("Current key is ignored or not buffered, process normally: {:?}", event);
                // Process current key normally
                self.process_key_action_inner(key_action, event, event_time).await
            }
            KeyBehaviorDecision::FlowTap => {
                if !key_action.is_morse() || !Self::is_flow_tap_enabled(self.keymap, key_action) {
                    self.process_key_action_inner(key_action, event, event_time).await;
                    return;
                }

                let action = Self::action_from_pattern(self.keymap, key_action, TAP); //tap action
                self.process_key_action_normal(action, event).await;
                // Drop any existing held entry at this position (e.g. an EarlyFired entry left by
                // a previous quick tap) before inserting the new one. The held buffer assumes one
                // entry per position; without this the release handler would find the stale entry
                // first via find_source_mut, skip the release report, and leave the key stuck down.
                self.held_buffer.remove_if(|k| k.event.source == event.source);
                let now = Instant::now();
                let time_out = now + Self::morse_timeout(self.keymap, key_action, true);
                self.held_buffer.push(HeldKey::new(
                    event,
                    *key_action,
                    KeyState::FlowTapped(action),
                    now,
                    time_out,
                ));
            }
        }
    }

    /// Fire held keys according to their decisions.
    ///
    /// This function fires held keys according to their decisions, and returns
    /// whether the keyboard state is updated after firing those keys and
    /// the updated decision for current key.
    async fn fire_held_keys(
        &mut self,
        mut decision_for_current_key: KeyBehaviorDecision,
        decisions: Vec<(KeyboardEventSource, HeldKeyDecision), 16>,
    ) -> (bool, KeyBehaviorDecision) {
        let mut keyboard_state_updated = false;
        // Fire buffered keys
        for (source, decision) in decisions {
            // Some decisions of held keys have been made, fire those keys
            // debug!("✅ Decision for held key: {:?}: {:?}", source, decision)
            match decision {
                HeldKeyDecision::UnilateralTap | HeldKeyDecision::FlowTap => {
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source)
                        && held_key.action.is_morse()
                    {
                        // Unilateral tap of the held key is triggered
                        debug!("Cleaning buffered morse key due to unilateral tap or flow tap");
                        match held_key.state {
                            KeyState::Pressed(_) | KeyState::Holding(_) => {
                                // In this state pattern is not surely finished,
                                // however an other key is pressed so terminate the sequence
                                // with a tap due to UnilateralTap decision; try to resolve as is
                                let pattern = match held_key.state {
                                    KeyState::Pressed(pattern) => pattern.followed_by_tap(), // The HeldKeyDecision turned this into tap!
                                    KeyState::Holding(pattern) => pattern,
                                    _ => unreachable!(),
                                };
                                debug!("Pattern after unilateral tap or flow tap: {:?}", pattern);
                                let action = Self::action_from_pattern(self.keymap, &held_key.action, pattern);
                                self.process_key_action_normal(action, held_key.event).await;
                                held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                // Push back after triggered tap
                                self.held_buffer.push(held_key);
                            }
                            KeyState::Released(pattern) => {
                                // In this state pattern is not surely finished,
                                // however an other key is pressed so terminate the sequence, try to resolve as is
                                debug!("Pattern after released, unilateral tap or flow tap: {:?}", pattern);
                                let action = Self::action_from_pattern(self.keymap, &held_key.action, pattern);
                                held_key.event.pressed = true;
                                self.process_key_action_tap(action, held_key.event).await;
                                // The tap is fully fired, don't push it back to buffer again
                                // Removing from the held buffer is like setting to an idle state
                            }
                            _ => (),
                        }
                    }
                }
                HeldKeyDecision::PermissiveHold | HeldKeyDecision::HoldOnOtherKeyPress => {
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        let action = if held_key.event.source.is_physical() {
                            self.keymap.get_action_with_layer_cache(held_key.event)
                        } else {
                            held_key.action
                        };

                        if action.is_morse() {
                            // Permissive hold of held key is triggered
                            debug!("Cleaning buffered morse key due to permissive hold or hold on other key press");
                            match held_key.state {
                                KeyState::Pressed(_) | KeyState::Holding(_) => {
                                    // In this state pattern is not surely finished,
                                    // however an other key is pressed so terminate the sequence
                                    // with a hold due to PermissiveHold/HoldOnOtherKeyPress decision; try to resolve as is
                                    let pattern = match held_key.state {
                                        KeyState::Pressed(pattern) => pattern.followed_by_hold(), // The HeldKeyDecision turned this into hold!
                                        KeyState::Holding(pattern) => pattern,
                                        _ => unreachable!(),
                                    };
                                    keyboard_state_updated = true;
                                    debug!("pattern after permissive hold: {:?}", pattern);
                                    let action = Self::action_from_pattern(self.keymap, &action, pattern);
                                    self.process_key_action_normal(action, held_key.event).await;
                                    held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                    // Push back after triggered hold
                                    self.held_buffer.push(held_key);
                                }
                                KeyState::Released(pattern) => {
                                    debug!("pattern after released, permissive hold: {:?}", pattern);
                                    let action = Self::action_from_pattern(self.keymap, &action, pattern);
                                    held_key.event.pressed = true;
                                    self.process_key_action_tap(action, held_key.event).await;
                                    // The tap is fully fired, don't push it back to buffer again
                                    // Removing from the held buffer is like setting to an idle state
                                }
                                _ => (),
                            }
                        }
                    }
                }
                HeldKeyDecision::Release => {
                    // Releasing the current key, will always be tapping, because timeout isn't here
                    let mut resolved = false;
                    if let Some(mut held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        // Always re-evaluate a physical key based on current layer state.
                        // A prior layer change (e.g. permissive hold activating a layer)
                        // may have changed what action this key maps to.
                        let key_action = if held_key.event.source.is_physical() {
                            self.keymap.get_action_with_layer_cache(held_key.event)
                        } else {
                            held_key.action
                        };
                        if key_action != held_key.action {
                            keyboard_state_updated = true;
                        }
                        debug!("Processing current key before releasing: {:?}", held_key.event);
                        if !key_action.is_morse() {
                            match key_action {
                                KeyAction::Single(action) => {
                                    self.process_key_action_normal(action, held_key.event).await;
                                }
                                KeyAction::Tap(action) => {
                                    self.process_key_action_tap(action, held_key.event).await;
                                }
                                KeyAction::No => {
                                    self.process_key_action_tap(key_action.to_action(), held_key.event)
                                        .await;
                                }
                                _ => unreachable!(),
                            }
                            resolved = true;
                        } else {
                            match held_key.state {
                                KeyState::Pressed(_) | KeyState::Holding(_) => {
                                    debug!("Cleaning buffered Release key");

                                    let pattern = match held_key.state {
                                        KeyState::Pressed(pattern) => pattern.followed_by_tap(), // TODO? should we double check the timeout with Instant::now() >= held_key.timeout_time?
                                        KeyState::Holding(pattern) => pattern,
                                        _ => unreachable!(),
                                    };

                                    debug!("pattern by decided tap release: {:?}", pattern);

                                    let final_action =
                                        Self::try_predict_final_action(self.keymap, &key_action, pattern);
                                    let defer_for_quick_tap = matches!(held_key.state, KeyState::Pressed(_))
                                        && !pattern.is_empty()
                                        && pattern.is_all_taps()
                                        && Self::quick_tap_window(self.keymap, &key_action).is_some();
                                    if let Some(action) = final_action
                                        && !defer_for_quick_tap
                                    {
                                        debug!("tap prediction {:?} -> {:?}", pattern, action);
                                        self.process_key_action_normal(action, held_key.event).await;
                                        held_key.state = KeyState::ProcessedButReleaseNotReportedYet(action);
                                        resolved = true;
                                    }
                                }
                                _ => {} // For morse, the releasing will not be processed immediately, so just ignore it
                            }
                            // Push back after triggered hold
                            self.held_buffer.push(held_key);
                        }
                    }

                    // Only clean the buffer (fire buffered normal keys) when the releasing key
                    // was actually resolved. If prediction failed for a morse key, it still needs
                    // time to resolve (via gap timeout), so normal keys must stay buffered to
                    // preserve correct key ordering.
                    if resolved {
                        decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                    }
                }
                HeldKeyDecision::Normal => {
                    // Check if the normal keys in the buffer should be triggered.
                    let trigger_normal = matches!(decision_for_current_key, KeyBehaviorDecision::CleanBuffer);

                    if trigger_normal && let Some(held_key) = self.held_buffer.remove_if(|k| k.event.source == source) {
                        debug!("Cleaning buffered normal key");
                        let action = if keyboard_state_updated && held_key.event.source.is_physical() {
                            self.keymap.get_action_with_layer_cache(held_key.event)
                        } else {
                            held_key.action
                        };

                        // Note: Morse like actions are not expected here.
                        assert!(!action.is_morse());
                        debug!("Tap Key {:?} now press down, action: {:?}", held_key.event, action);
                        self.process_key_action_inner(&action, held_key.event, held_key.press_time)
                            .await;
                    }
                }
                _ => (),
            }
        }
        (keyboard_state_updated, decision_for_current_key)
    }

    /// Make decisions for current key and each held key.
    ///
    /// This function iterates all held keys and makes decision for them if a special mode is triggered, such as permissive hold, etc.
    fn make_decisions_for_keys(
        &mut self,
        key_action: &KeyAction,
        event: KeyboardEvent,
    ) -> (
        KeyBehaviorDecision,
        Vec<(KeyboardEventSource, HeldKeyDecision), HOLD_BUFFER_SIZE>,
    ) {
        // Decision of current key and held keys
        let mut decision_for_current_key = KeyBehaviorDecision::Ignore;
        let mut decisions: Vec<(_, HeldKeyDecision), HOLD_BUFFER_SIZE> = Vec::new();

        // When pressing a morse key, check flow tap first.
        if event.pressed
            && key_action.is_morse()
            && Self::is_flow_tap_enabled(self.keymap, key_action)
            && self.last_press_time.elapsed() < self.keymap.morse_prior_idle_time()
        {
            // It's in key streak, trigger the first tap action
            debug!("Flow tap detected, trigger tap action for current morse key");

            decision_for_current_key = KeyBehaviorDecision::FlowTap;
        }

        // Whether the held buffer needs to be checked.
        let check_held_buffer = event.pressed
            || self
                .held_buffer
                .find_source(event.source)
                .is_some_and(|k| matches!(k.state, KeyState::Pressed(_) | KeyState::Released(_)));

        if check_held_buffer {
            // First, sort by press time
            self.held_buffer.keys.sort_unstable_by_key(|k| k.press_time);

            // Check all unresolved held keys, calculate their decision one-by-one
            for held_key in self
                .held_buffer
                .keys
                .iter()
                .filter(|k| matches!(k.state, KeyState::Pressed(_) | KeyState::Released(_)))
            {
                // Releasing a key is already buffered
                if !event.pressed && held_key.event.source == event.source {
                    debug!("Releasing a held key: {:?}", event);
                    let _ = decisions.push((held_key.event.source, HeldKeyDecision::Release));
                    decision_for_current_key = KeyBehaviorDecision::Release;
                    continue;
                }

                // Buffered normal keys should be added to the decision list,
                // they will be processed later according to the decision of current key
                if !held_key.action.is_morse() && matches!(held_key.state, KeyState::Pressed(_)) {
                    let _ = decisions.push((held_key.event.source, HeldKeyDecision::Normal));
                    continue;
                }

                // The remaining keys are not same as the current key, check only morse keys
                if held_key.event.source != event.source && held_key.action.is_morse() {
                    let mode = Self::tap_hold_mode(self.keymap, &held_key.action);

                    if event.pressed {
                        // The current key is being pressed

                        if decision_for_current_key == KeyBehaviorDecision::FlowTap
                            && matches!(held_key.state, KeyState::Pressed(_))
                            && Self::is_flow_tap_enabled(self.keymap, &held_key.action)
                        {
                            debug!("Flow tap triggered, resolve buffered morse key as tapping");
                            // If flow tap of current key is triggered, tapping all held keys
                            let _ = decisions.push((held_key.event.source, HeldKeyDecision::FlowTap));
                            continue;
                        }

                        // Check morse key mode
                        match mode {
                            MorseMode::PermissiveHold => {
                                // Permissive hold mode checks key releases, so push current key press into buffer.
                                decision_for_current_key = KeyBehaviorDecision::Buffer;
                            }
                            MorseMode::HoldOnOtherPress => {
                                debug!(
                                    "Trigger morse key due to hold on other key press: {:?}",
                                    held_key.action
                                );
                                let _ = decisions.push((held_key.event.source, HeldKeyDecision::HoldOnOtherKeyPress));
                                decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                            }
                            MorseMode::Normal => {
                                // Normal mode: resolve a same-hand HRM as tap on press when
                                // unilateral_tap is enabled, so the roll fires in the correct
                                // order (HRM tap first, then the new key).
                                let unilateral_tap = Self::is_unilateral_tap_enabled(self.keymap, &held_key.action);
                                if unilateral_tap
                                    && matches!(held_key.state, KeyState::Pressed(_))
                                    && let KeyboardEventSource::Key(pos1) = held_key.event.source
                                    && let KeyboardEventSource::Key(pos2) = event.source
                                {
                                    let hand1 = self.keymap.hand_at(pos1.row as usize, pos1.col as usize);
                                    let hand2 = self.keymap.hand_at(pos2.row as usize, pos2.col as usize);
                                    if hand1.is_same_side(hand2) {
                                        debug!(
                                            "Unilateral tap on press (Normal mode): resolving HRM as tap for correct roll order"
                                        );
                                        let _ = decisions.push((held_key.event.source, HeldKeyDecision::UnilateralTap));
                                        decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                                        continue;
                                    }
                                }
                            }
                        }
                    } else {
                        let unilateral_tap = Self::is_unilateral_tap_enabled(self.keymap, &held_key.action);

                        // 1. Check unilateral tap of held key
                        // Note: `decision for current key == Release` means that current held key is pressed AFTER the current releasing key,
                        // releasing a key should not trigger unilateral tap of keys which are pressed AFTER the released key
                        if unilateral_tap
                            && event.source != held_key.event.source
                            && decision_for_current_key != KeyBehaviorDecision::Release
                            && let KeyboardEventSource::Key(pos1) = held_key.event.source
                            && let KeyboardEventSource::Key(pos2) = event.source
                        {
                            let hand1 = self.keymap.hand_at(pos1.row as usize, pos1.col as usize);
                            let hand2 = self.keymap.hand_at(pos2.row as usize, pos2.col as usize);

                            if hand1.is_same_side(hand2) {
                                debug!("Unilateral tap triggered, resolve morse key as tapping");
                                let _ = decisions.push((held_key.event.source, HeldKeyDecision::UnilateralTap));
                                continue;
                            }
                        }

                        // The current key is being released, check only the held key in permissive hold mode
                        if decision_for_current_key != KeyBehaviorDecision::Release && mode == MorseMode::PermissiveHold
                        {
                            debug!("Permissive hold!");
                            // Check first current releasing key is in the buffer, AND after the current key
                            let _ = decisions.push((held_key.event.source, HeldKeyDecision::PermissiveHold));
                            decision_for_current_key = KeyBehaviorDecision::CleanBuffer;
                        }
                    }
                }
            }
        }
        (decision_for_current_key, decisions)
    }

    async fn process_key_action_inner(
        &mut self,
        original_key_action: &KeyAction,
        event: KeyboardEvent,
        event_time: Instant,
    ) {
        // Another key going down deactivates active positive forks unless the
        // fork opts out (QMK key override semantics)
        if event.pressed {
            self.deactivate_forks_on_other_key(original_key_action).await;
        }

        // Start forks
        let (key_action, dropped_modifiers) = self.try_start_forks(original_key_action, event);

        // Send the modifier release in its own report. macOS may apply the key first if both share a report.
        if dropped_modifiers {
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }

        #[cfg(feature = "_ble")]
        LAST_KEY_TIMESTAMP.signal(Instant::now().as_secs() as u32);

        let held_modifiers_before = self.held_modifiers();

        if !key_action.is_morse() {
            match key_action {
                // An unbound key still emits an `ActionEvent` (`Action::No`) so
                // subscribers like the Qube auto layer can react to the press.
                KeyAction::No => self.process_key_action_normal(Action::No, event).await,
                KeyAction::Transparent => (),
                KeyAction::Single(action) => {
                    debug!("Process Single key action: {:?}, {:?}", action, event);
                    self.process_key_action_normal(action, event).await;
                }
                KeyAction::Tap(action) => self.process_key_action_tap(action, event).await,
                _ => unreachable!(),
            }
        } else {
            self.process_key_action_morse(&key_action, event, event_time).await;
        }

        // If this event changed the explicit modifiers, held fork triggers may
        // switch branches mid-hold
        if self.held_modifiers() != held_modifiers_before {
            self.reevaluate_forks(event).await;
        }

        // Restore the modifiers the fork suppressed
        if self.try_finish_forks(event) {
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }
    }

    /// Replaces the incoming key_action if a fork is configured for that key.
    /// The replacement decision is made at key_press time, and the decision
    /// is kept until the key is released.
    /// Also returns whether the fork suppresses held modifiers.
    fn try_start_forks(&mut self, key_action: &KeyAction, event: KeyboardEvent) -> (KeyAction, bool) {
        if self.keymap.forks_is_empty() {
            return (*key_action, false);
        }

        if !event.pressed {
            // Release the replacement; the fork is deactivated after the release report is sent
            if let Some(active) = self
                .fork_states
                .iter()
                .flatten()
                .find(|active| active.event.source == event.source)
            {
                debug!("replace input with fork action {:?}", active);
                return (active.replacement, false);
            }
            return (*key_action, false);
        }

        let mut decision_state = StateBits {
            // "explicit modifiers" includes the effect of one-shot modifiers, held modifiers keys only
            modifiers: self.resolve_explicit_modifiers(event.pressed),
            leds: LedIndicator::from_bits(LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed)),
            mouse: MouseButtons::from_bits(self.mouse.report.buttons),
        };
        let layer_bit = 1u32.checked_shl(self.keymap.pressed_layer(event.source).into());

        let fork_states = &self.fork_states;
        let fork_keep_mask = &mut self.fork_keep_mask;
        let (replacement, chain_starter, combined_suppress, starter_positive) = self.keymap.with_forks(|forks| {
            let mut triggered_forks = [false; FORK_MAX_NUM]; // used to avoid loops
            let mut chain_starter: Option<usize> = None;
            let mut combined_suppress = ModifierCombination::default();
            let mut starter_positive = false;
            let mut replacement = *key_action;

            'bind: loop {
                for (i, fork) in forks.iter().enumerate() {
                    if fork.options.enabled()
                        && !triggered_forks[i]
                        && fork_states[i].is_none()
                        && fork.trigger == replacement
                        && (fork.layers == u32::MAX || layer_bit.is_some_and(|bit| fork.layers & bit != 0))
                    {
                        let decision = fork.options.activate_on_trigger_down() && fork.is_positive(decision_state);

                        if !decision && fork.negative_output == KeyAction::Transparent {
                            continue;
                        }

                        replacement = if decision {
                            fork.positive_output
                        } else {
                            fork.negative_output
                        };

                        let suppress = fork.suppressed_modifiers;

                        combined_suppress |= suppress;

                        // Matched modifiers stay kept unless suppressed; modifiers
                        // pressed after activation re-add themselves to the mask
                        *fork_keep_mask = (*fork_keep_mask | fork.match_any.modifiers) & !suppress;

                        if chain_starter.is_none() {
                            chain_starter = Some(i);
                            starter_positive = decision;
                        }

                        if fork.bindable {
                            // If this fork is bindable look for other not yet activated forks,
                            // which can be triggered by that the current replacement key
                            triggered_forks[i] = true; // Avoid triggering the same fork again -> no infinite loops either

                            // For the next fork evaluations, update the decision state
                            // with the suppressed modifiers
                            decision_state.modifiers &= !suppress;
                            continue 'bind;
                        }

                        //return final decision is ready
                        break 'bind;
                    }
                }

                // No (more) forks were triggered, so we are done
                break 'bind;
            }

            (replacement, chain_starter, combined_suppress, starter_positive)
        });

        if let Some(initial) = chain_starter {
            // After the initial fork triggered, we have switched to "bind mode".
            // The later triggered forks will not really activate, only update
            // the replacement decision and modifier suppressions of the initially
            // triggered fork, which is here marked as active:
            self.fork_states[initial] = Some(ActiveFork {
                replacement,
                suppress: combined_suppress,
                positive: starter_positive,
                event,
            });
        }

        // Modifiers the replacement adds back are not dropped
        let readded = match replacement {
            KeyAction::Single(Action::KeyWithModifier(_, modifiers)) => modifiers,
            _ => ModifierCombination::default(),
        };
        let held = self.resolve_explicit_modifiers(event.pressed);
        let dropped = held & combined_suppress & !self.fork_keep_mask & !readded;

        // No (or no more) forks were triggered, so we are done
        (replacement, dropped.into_bits() != 0)
    }

    // Release of forked key must deactivate the fork
    // (explicit modifier suppressing effect will be stopped only AFTER the release hid report is sent)
    // Returns whether the resolved modifiers changed
    fn try_finish_forks(&mut self, event: KeyboardEvent) -> bool {
        let modifiers_before = self.resolve_modifiers(false);
        if !event.pressed {
            for fork_state in self.fork_states.iter_mut() {
                if fork_state.is_some_and(|active| active.event.source == event.source) {
                    *fork_state = None;
                }
            }
        }
        self.resolve_modifiers(false) != modifiers_before
    }

    /// Re-evaluate held fork triggers after this event changed the explicit
    /// modifiers, switching branches mid-hold when the fork's activation
    /// options allow it (QMK key override semantics).
    async fn reevaluate_forks(&mut self, event: KeyboardEvent) {
        if self.keymap.forks_is_empty() {
            return;
        }

        let decision_state = StateBits {
            modifiers: self.resolve_explicit_modifiers(event.pressed),
            leds: LedIndicator::from_bits(LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed)),
            mouse: MouseButtons::from_bits(self.mouse.report.buttons),
        };

        let fork_states = &self.fork_states;
        let mut swaps: heapless::Vec<ForkSwap, FORK_MAX_NUM> = heapless::Vec::new();
        self.keymap.with_forks(|forks| {
            for (i, fork) in forks.iter().enumerate() {
                let Some(active) = fork_states[i] else {
                    continue;
                };
                // Chains keep their press-time decision; forks without mid-hold
                // activation options keep their decision latched (legacy behavior)
                if fork.bindable || !fork.options.reevaluates_mid_hold() {
                    continue;
                }
                let positive = fork.is_positive(decision_state);
                if positive == active.positive {
                    continue;
                }
                if positive {
                    // Mid-hold activation is gated by the event that caused it
                    let allowed = if event.pressed {
                        fork.options.activate_on_required_mod_down()
                    } else {
                        fork.options.activate_on_negative_mod_up()
                    };
                    if !allowed {
                        continue;
                    }
                    let _ = swaps.push(ForkSwap {
                        idx: i,
                        active,
                        output: fork.positive_output,
                        suppress: fork.suppressed_modifiers,
                        match_any_mods: fork.match_any.modifiers,
                        positive: true,
                    });
                } else {
                    // Deactivation when the state no longer matches is not gated
                    let _ = swaps.push(ForkSwap {
                        idx: i,
                        active,
                        output: if fork.options.no_reregister_trigger() {
                            KeyAction::No
                        } else {
                            fork.negative_output
                        },
                        suppress: ModifierCombination::new(),
                        match_any_mods: fork.match_any.modifiers,
                        positive: false,
                    });
                }
            }
        });

        for swap in swaps {
            self.swap_fork_output(swap).await;
        }
    }

    /// Deactivate active positive forks when an unrelated, non-modifier key
    /// goes down (QMK key override semantics; a fork opts out with
    /// `no_unregister_on_other_key_down`).
    async fn deactivate_forks_on_other_key(&mut self, key_action: &KeyAction) {
        let is_modifier = match key_action {
            KeyAction::Single(Action::Modifier(_)) => true,
            KeyAction::Single(Action::Key(KeyCode::Hid(key))) => key.is_modifier(),
            _ => false,
        };
        if self.keymap.forks_is_empty() || is_modifier {
            return;
        }

        let fork_states = &self.fork_states;
        let mut swaps: heapless::Vec<ForkSwap, FORK_MAX_NUM> = heapless::Vec::new();
        self.keymap.with_forks(|forks| {
            for (i, fork) in forks.iter().enumerate() {
                if let Some(active) = fork_states[i]
                    && active.positive
                    && !fork.bindable
                    && !fork.options.no_unregister_on_other_key_down()
                    && fork.trigger != *key_action
                {
                    let _ = swaps.push(ForkSwap {
                        idx: i,
                        active,
                        output: if fork.options.no_reregister_trigger() {
                            KeyAction::No
                        } else {
                            fork.negative_output
                        },
                        suppress: ModifierCombination::new(),
                        match_any_mods: fork.match_any.modifiers,
                        positive: false,
                    });
                }
            }
        });

        for swap in swaps {
            self.swap_fork_output(swap).await;
        }
    }

    /// Swap a held fork's registered output mid-hold: release the old output,
    /// then press the new one. Only simple key actions can be swapped.
    async fn swap_fork_output(&mut self, swap: ForkSwap) {
        let swappable = |a: &KeyAction| matches!(a, KeyAction::No | KeyAction::Single(_));
        if !swappable(&swap.active.replacement) || !swappable(&swap.output) {
            return;
        }

        debug!("fork output swap: {:?} -> {:?}", swap.active.replacement, swap.output);

        // Update the modifier suppression before any report goes out
        self.fork_keep_mask = (self.fork_keep_mask | swap.match_any_mods) & !swap.suppress;
        self.fork_states[swap.idx] = Some(ActiveFork {
            replacement: swap.output,
            suppress: swap.suppress,
            positive: swap.positive,
            event: swap.active.event,
        });

        // Release the old output, then press the new one
        if let KeyAction::Single(action) = swap.active.replacement {
            let mut release = swap.active.event;
            release.pressed = false;
            self.process_key_action_normal(action, release).await;
        }
        if let KeyAction::Single(action) = swap.output {
            let mut press = swap.active.event;
            press.pressed = true;
            self.process_key_action_normal(action, press).await;
        }
    }

    /// Trigger a combo that is delayed(if exists).
    ///
    /// A combo is delayed when it's **triggered** but it's a "subset" of another combo, like combo "asd" and combo "asdf".
    /// When "asd" is pressed, combo "asd" is delayed due to there's "asdf" combo. The delayed combo will be triggered when:
    /// - Timeout
    /// - Any of the key in the delayed combo is released
    /// - Current delayed combos are interrupted
    ///
    /// When multiple combos are delayed, this function will only trigger the longest one, for example,
    /// combo "as", "sd" and "asd" are delayed, this function will only trigger "asd", and clear the combo state of "as"/"sd"
    ///
    /// If the full combo("asdf") is triggered, the delayed combo will be cleared without triggering it.
    ///
    /// Parameters:
    /// - `key_action`: The action of the key that triggered this function
    /// - `event`: The keyboard event. When pressing (interrupting), trigger any delayed combo.
    ///   When releasing, only trigger combos that contain the key_action.
    async fn trigger_delayed_combo(&mut self, key_action: &KeyAction, event: KeyboardEvent) {
        let delayed = self.keymap.with_combos(|combos| {
            combos
                .iter()
                .enumerate()
                .filter_map(|(i, c)| {
                    let c = c.as_ref()?;
                    (c.is_pending() && (event.pressed || c.config.contains(key_action))).then_some((c.size(), i))
                })
                .max_by_key(|&(size, _)| size)
                .map(|(_, i)| i)
        });
        if let Some(idx) = delayed {
            self.fire_combo(idx, Instant::now()).await;
        }
    }

    /// Fire the combo `idx`:
    /// - drop the chord keys from the held buffer
    /// - reset the combos it shadows
    /// - dispatch its output
    async fn fire_combo(&mut self, idx: usize, at: Instant) {
        let Some((output, chord)) = self
            .keymap
            .with_combos_mut(|combos| combos[idx].as_mut().map(|c| (c.trigger(), c.config.actions.clone())))
        else {
            return;
        };
        debug!("[Combo] {:?} triggered", output);
        self.held_buffer
            .keys
            .retain(|item| item.state != KeyState::WaitingCombo || !chord.contains(&item.action));
        self.reset_shadowed_combos(&chord);
        self.process_key_action(&output, KeyboardEvent::combo(idx as u8, true), at)
            .await;
    }

    // Reset combos shadowed by a just-triggered combo: any *other* combo that is
    // fully pressed but not yet triggered and shares at least one key with the
    // triggered combo.
    fn reset_shadowed_combos(&mut self, triggered_actions: &[KeyAction]) {
        self.keymap.with_combos_mut(|combos| {
            combos.iter_mut().filter_map(|c| c.as_mut()).for_each(|c| {
                if c.is_pending() && c.config.actions.iter().any(|a| triggered_actions.contains(a)) {
                    info!("Resetting shadowed combo: {:?}", c,);
                    c.reset();
                }
            });
        });
    }

    /// Handle combos before the key is processed, returns `true` if the key
    /// should still be processed as a normal key.
    async fn process_combo(&mut self, key_action: &KeyAction, event: KeyboardEvent, event_time: Instant) -> bool {
        let current_layer = self.keymap.get_activated_layer();

        // First, when releasing a key, check whether there's untriggered combo, if so, triggerer it first
        if !event.pressed {
            self.trigger_delayed_combo(key_action, event).await;
        }

        // If this is a re-press of a key belonging to an already-triggered combo
        // (the user released one chord key and pressed it again while the other
        // is still down), reassert its bit in the combo state and swallow the
        // press: its release is consumed by the combo below, so dispatching the
        // press would leave the key stuck on the host.
        if event.pressed {
            let reasserted = self.keymap.with_combos_mut(|combos| {
                let mut any = false;
                for combo in combos.iter_mut().filter_map(|c| c.as_mut()) {
                    if combo.reassert_if_triggered(key_action) {
                        any = true;
                    }
                }
                any
            });
            if reasserted {
                debug!("[Combo] re-press of triggered-combo key swallowed: {:?}", key_action);
                return false;
            }
        }
        // Combo idle cooldown: skip combo recording if within idle window
        // Equivalent to ZMK's require-prior-idle-ms. Key still dispatches normally.
        let skip_combo = event.pressed
            && self
                .keymap
                .combo_prior_idle_time()
                .is_some_and(|idle_time| self.last_press_time.elapsed() < idle_time);

        let max_size_of_updated_combo = if skip_combo {
            None
        } else {
            self.keymap.with_combos_mut(|combos| {
                combos
                    .iter_mut()
                    .filter_map(|c| c.as_mut())
                    .map(|c| {
                        if c.update(key_action, event, current_layer) {
                            info!("Updated combo: {:?}", c);
                            c.size()
                        } else {
                            0
                        }
                    })
                    .max()
            })
        };

        if event.pressed
            && let Some(max_size) = max_size_of_updated_combo
            && max_size > 0
        {
            // If the max_size > 0, there's at least one combo is updated
            self.held_buffer.push(HeldKey::new(
                event,
                *key_action,
                KeyState::WaitingCombo,
                event_time,
                event_time + self.keymap.combo_timeout(),
            ));

            // Only one combo is updated, and triggered
            let triggered = self.keymap.with_combos(|combos| {
                combos
                    .iter()
                    .position(|c| c.as_ref().is_some_and(|c| c.is_pending() && c.size() == max_size))
            });
            if let Some(idx) = triggered {
                self.fire_combo(idx, event_time).await;
            }
            false
        } else {
            // No combo is updated, dispatch combos
            if !event.pressed {
                info!("Releasing keys in combo: {:?} {:?}", event, key_action);

                // Overlapping triggered combos can each fully release on the same key
                // (e.g. `M+,` and `,+.` both sharing Comma), so collect every combo
                // output that unwinds — not just the first — otherwise the others
                // stay stuck on the host.
                let mut combo_outputs: Vec<(u8, KeyAction), COMBO_MAX_NUM> = Vec::new();
                let mut releasing_triggered_combo = false;

                self.keymap.with_combos_mut(|combos| {
                    for (i, combo) in combos.iter_mut().enumerate() {
                        let Some(combo) = combo else { continue };
                        if combo.config.contains(key_action) {
                            // Releasing a combo key in triggered combo
                            releasing_triggered_combo |= combo.is_triggered();
                            info!("[Combo] releasing: {:?}", combo);

                            // Release the combo key, check whether the combo is fully released
                            if combo.update_released(key_action) {
                                debug!("[Combo] {:?} is released", combo.config.output);
                                let _ = combo_outputs.push((i as u8, combo.config.output));
                            }
                        }
                    }
                });

                // Releasing a triggered combo: release every combo output whose combo
                // fully unwound, in iteration order. A partial release (combo output
                // still held) consumes the event without sending anything.
                if releasing_triggered_combo {
                    for (idx, output) in &combo_outputs {
                        self.process_key_action(output, KeyboardEvent::combo(*idx, false), event_time)
                            .await;
                    }
                    return false;
                }
            }

            // When no key is updated(the combo is interruptted), or a key is released,
            self.dispatch_combos(key_action, event).await;
            true
        }
    }

    // Dispatch combo keys buffered in the held buffer when the combo isn't being triggered.
    async fn dispatch_combos(&mut self, key_action: &KeyAction, event: KeyboardEvent) {
        self.trigger_delayed_combo(key_action, event).await;

        // Dispatch every waiting key, earliest press first. Dispatching one key can
        // remove and re-push others, so look the next one up again instead of
        // reusing an index.
        while let Some(i) = self
            .held_buffer
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.state == KeyState::WaitingCombo)
            .min_by_key(|(_, k)| k.press_time)
            .map(|(i, _)| i)
        {
            let key = self.held_buffer.keys.remove(i);
            debug!("[Combo] Dispatching combo: {:?}", key);
            self.process_key_action(&key.action, key.event, key.press_time).await;
        }

        // Keep triggered combos intact so their releases can still be matched.
        self.keymap.with_combos_mut(|combos| {
            combos
                .iter_mut()
                .filter_map(|combo| combo.as_mut())
                .filter(|combo| !combo.is_triggered())
                .for_each(Combo::reset);
        });
    }

    async fn process_magic_action(&mut self, action: MagicAction) {
        let mut config = self.keymap.magic_config();
        config.apply(action);
        self.keymap.set_magic_config(config);

        #[cfg(feature = "storage")]
        crate::storage::store_unchecked(crate::storage::StorageItem::MagicConfig(config)).await;

        // QMK's clear_keyboard() clears registered HID outputs while leaving
        // combo, fork, layer, and tap-hold authoring state intact. Pending
        // actions therefore continue to resolve against the new mapping.
        self.registered.clear();

        if let Some(layer) = self.osl_state.value().copied() {
            self.keymap.deactivate_layer(layer);
        }
        self.osl_state = OneShotState::None;
        self.osl_deadline = None;
        self.osm_state = OneShotState::None;
        self.osm_deadline = None;
        self.caps_word.deactivate();
        self.last_key_code = HidKeyCode::No;

        #[cfg(feature = "ergohaven_window_switching")]
        {
            self.window_switch = None;
        }

        let mouse_was_active = {
            let report = self.mouse.report;
            report.buttons != 0 || report.x != 0 || report.y != 0 || report.wheel != 0 || report.pan != 0
        };
        self.mouse = MouseState::new();
        self.keymap.set_mouse_buttons(0);

        self.send_keyboard_report(ModifierCombination::default()).await;
        self.media_report.usage_id = 0;
        self.send_media_report().await;
        self.system_control_report.usage_id = 0;
        self.send_system_control_report().await;
        if mouse_was_active {
            self.send_mouse_report().await;
        }
    }

    async fn process_key_action_normal(&mut self, action: Action, event: KeyboardEvent) {
        if let Action::User(id) = action
            && let Some(magic) = MagicAction::from_user_id(id)
        {
            if event.pressed {
                self.process_magic_action(magic).await;
            }
            return;
        }

        publish_event_async(ActionEvent {
            action,
            keyboard_event: event,
        })
        .await;

        match action {
            Action::No => {}
            Action::Key(key) => match key {
                KeyCode::Hid(hid) => self.process_action_key(hid, ModifierCombination::new(), event).await,
                // Consumer/system keys with no HID alias are dispatched directly here.
                KeyCode::Consumer(consumer) => {
                    self.process_action_consumer_control(consumer, event).await;
                    self.update_osm(event);
                    self.update_osl(event);
                }
                KeyCode::SystemControl(system_control) => {
                    self.process_action_system_control(system_control, event).await;
                    self.update_osm(event);
                    self.update_osl(event);
                }
                _ => warn!("KeyCode variant not supported: {:?}", key),
            },
            Action::LayerOn(layer_num) => self.process_action_layer_switch(layer_num, event),
            Action::LayerOff(layer_num) => {
                // Turn off a layer temporarily when the key is pressed
                // Reactivate the layer after the key is released
                if event.pressed {
                    self.keymap.deactivate_layer(layer_num);
                }
            }
            Action::LayerToggle(layer_num) => {
                // Toggle a layer when the key is release
                if !event.pressed {
                    self.keymap.toggle_layer(layer_num);
                }
            }
            Action::LayerToggleOnly(layer_num) => {
                // Activate a layer and deactivate all other layers(except default layer)
                if event.pressed {
                    // Disable all layers except the default layer
                    let default_layer = self.keymap.get_default_layer();
                    let (_, _, num_layer) = self.keymap.get_keymap_config();
                    for i in 0..num_layer as u8 {
                        if i != default_layer {
                            self.keymap.deactivate_layer(i);
                        }
                    }
                    // Activate the target layer
                    self.keymap.activate_layer(layer_num);
                }
            }
            Action::DefaultLayer(layer_num) => {
                // Set the default layer
                self.keymap.set_default_layer(layer_num);
            }
            Action::PersistentDefaultLayer(layer_num) => {
                // Set the default layer and persist it so it survives a reboot
                self.keymap.set_default_layer(layer_num);
                // Persist only if the layer was valid (set_default_layer rejects out-of-range)
                #[cfg(feature = "storage")]
                if event.pressed && self.keymap.get_default_layer() == layer_num {
                    crate::storage::store_unchecked(crate::storage::StorageItem::DefaultLayer(layer_num)).await;
                }
            }
            Action::Modifier(modifiers) => {
                let modifiers = self.keymap.magic_config().resolve_modifiers(modifiers);
                if event.pressed {
                    self.register_key(HidKeyCode::No, modifiers, event);
                } else {
                    self.unregister_key(HidKeyCode::No, modifiers, event);
                }
                //report the modifier press/release in its own hid report
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
                self.update_osl(event);
            }
            Action::TriggerMacro(idx) => {
                let nested = event.source == KeyboardEventSource::Macro;
                if !self.keymap.macros(|m| m.queue(idx, event.pressed, nested)) {
                    warn!("Macro queue full, dropped macro {}", idx);
                }
            }
            Action::KeyWithModifier(key_code, modifiers) => self.process_action_key(key_code, modifiers, event).await,
            Action::LayerOnWithModifier(layer_num, modifiers) => {
                let modifiers = self.keymap.magic_config().resolve_modifiers(modifiers);
                if event.pressed {
                    self.register_key(HidKeyCode::No, modifiers, event);
                } else {
                    self.unregister_key(HidKeyCode::No, modifiers, event);
                }
                self.process_action_layer_switch(layer_num, event);
                self.send_keyboard_report_with_resolved_modifiers(event.pressed).await
            }
            Action::OneShotLayer(l) => {
                self.process_action_osl(l, event).await;
                // Process OSM to avoid the OSL state stuck when an OSL is followed by an OSM
                self.update_osm(event);
            }
            Action::OneShotModifier(m) => {
                self.process_action_osm(self.keymap.magic_config().resolve_modifiers(m), event)
                    .await;
                // Process OSL to avoid the OSM state stuck when an OSM is followed by an OSL
                self.update_osl(event);
            }
            Action::OneShotKey(_k) => warn!("One-shot key is not supported: {:?}", action),
            Action::Light(_light_action) => warn!("Light control is not supported"),
            Action::KeyboardControl(c) => self.process_action_keyboard_control(c, event).await,
            Action::Special(special_key) => self.process_action_special(special_key, event).await,
            Action::User(id) => {
                #[cfg(feature = "ergohaven_layer_cycling")]
                if matches!(id, 52 | 53) {
                    if event.pressed && self.keymap.cycle_layer(id == 52, event.source) {
                        // Cycling replaced the whole layer mask; pending OSL no longer owns it.
                        self.osl_state = OneShotState::None;
                        self.osl_deadline = None;
                    }
                    return;
                }
                #[cfg(feature = "ergohaven_window_switching")]
                if (54..=55).contains(&id) {
                    if event.pressed {
                        // Tap-hold resolution can publish a layer change during this
                        // same key event, before the new window session starts.
                        while self.window_layer_subscriber.try_next_message_pure().is_some() {
                            self.cancel_window_switch().await;
                        }
                        let starting = self.window_switch.is_none();
                        let modifier = self.window_switch.map(|(modifier, _)| modifier).unwrap_or_else(|| {
                            match self.universal_symbols.platform() {
                                crate::universal_symbols::Platform::Pc => ModifierCombination::LALT,
                                crate::universal_symbols::Platform::Mac => ModifierCombination::LGUI,
                            }
                        });
                        self.window_switch = Some((modifier, Instant::now() + Duration::from_millis(650)));
                        if starting {
                            self.send_keyboard_report_with_resolved_modifiers(true).await;
                        }
                    }
                    let mods = if id == 55 {
                        ModifierCombination::LSHIFT
                    } else {
                        ModifierCombination::new()
                    };
                    self.process_action_key(HidKeyCode::Tab, mods, event).await;
                    if event.pressed {
                        for entry in self
                            .registered
                            .iter_mut()
                            .filter(|entry| entry.source == event.source && entry.keycode == HidKeyCode::Tab)
                        {
                            entry.window_switch_key = true;
                        }
                    }
                    return;
                }
                #[cfg(feature = "ergohaven_language_helpers")]
                let had_action_report = match self.process_ruen_user_action(id, event).await {
                    Some(sent) => sent,
                    None => self.process_universal_symbols_user_action(id, event).await,
                };
                #[cfg(all(feature = "universal_symbols", not(feature = "ergohaven_language_helpers")))]
                let had_action_report = self.process_universal_symbols_user_action(id, event).await;
                #[cfg(not(feature = "universal_symbols"))]
                let (had_action_report, _) = (false, id);

                let osm_consumed = self.update_osm(event);
                if osm_consumed && !had_action_report && self.keymap.one_shot_modifiers_config().activate_on_keypress {
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                self.update_osl(event);
            }
            Action::TriLayerLower => {
                // Tri-layer lower, turn layer 1 on and update layer state
                self.process_action_layer_switch(1, event);
                self.keymap.update_fn_layer_state();
            }
            Action::TriLayerUpper => {
                // Tri-layer upper, turn layer 2 on and update layer state
                self.process_action_layer_switch(2, event);
                self.keymap.update_fn_layer_state();
            }
            #[cfg(feature = "steno")]
            Action::Steno(key) => crate::channel::try_send_hid_report(self.steno.on_event(key, event.pressed)),
            _ => warn!("Action variant not supported: {:?}", action),
        }
    }

    /// Tap action, send a key when the key is pressed, then release the key.
    async fn process_key_action_tap(&mut self, action: Action, mut event: KeyboardEvent) {
        debug!("TAP action: {:?}, {:?}", action, event);

        if event.pressed {
            self.process_key_action_normal(action, event).await;

            // Wait 10ms, then send release
            Timer::after_millis(10).await;

            event.pressed = false;
            self.process_key_action_normal(action, event).await;
        }
    }

    pub fn print_buffer(&self) {
        self.held_buffer
            .keys
            .iter()
            .enumerate()
            .for_each(|(i, k)| info!("\n✅Held buffer {}: {:?}, state: {:?}", i, k.event, k.state));
    }

    /// Calculates the combined effect of "explicit modifiers":
    /// - registered modifiers
    /// - one-shot modifiers
    pub fn resolve_explicit_modifiers(&self, pressed: bool) -> ModifierCombination {
        // if a one-shot modifier is active, decorate the hid report of keypress with those modifiers
        let mut result = self.held_modifiers();

        // OneShotState::Held keeps the temporary modifiers active until the key is released
        if pressed {
            if let Some(osm) = self.osm_state.value() {
                result |= *osm;
            }
        } else if let OneShotState::Held(osm) = self.osm_state {
            // One shot modifiers usually "released" together with the key release,
            // except when oneshot is in "held mode" (to allow Alt+Tab like use cases)
            // In this later case Held -> None state change will report
            // the "modifier released" change in a separate hid report
            result |= osm;
        };

        result
    }

    /// Calculates the combined effect of all modifiers:
    /// - registered (held) modifiers keys
    /// - one-shot modifiers
    /// - `KeyWithModifier` modifiers, until the next press
    /// - possible fork related modifier suppressions
    pub fn resolve_modifiers(&mut self, pressed: bool) -> ModifierCombination {
        // "explicit" modifiers: one-shot modifier, registered held modifiers:
        let mut result = self.resolve_explicit_modifiers(pressed);

        // The triggered forks suppress their configured 'suppressed_modifiers'
        let mut fork_suppress = ModifierCombination::default();
        for fork_state in self.fork_states.iter().flatten() {
            fork_suppress |= fork_state.suppress;
        }

        // Some of these suppressions could have been canceled after the fork activation
        // by "explicit" modifier key presses - fork_keep_mask collects these:
        fork_suppress &= !self.fork_keep_mask;

        // Execute the remaining suppressions
        result &= !fork_suppress;

        // Apply the modifiers from registered [`Action::KeyWithModifiers`],
        // the suppression effect of forks should not apply on these
        for k in self.registered.iter().filter(|k| k.keycode != HidKeyCode::No) {
            result |= k.mods;
        }

        #[cfg(feature = "ergohaven_window_switching")]
        if let Some((modifier, _)) = self.window_switch {
            result |= modifier;
        }

        // Apply Caps Word shift
        if self.caps_word.is_active() && pressed && self.caps_word.is_shift_current() {
            result |= ModifierCombination::new().with_left_shift(true);
        }

        result
    }

    // Process a basic keypress/release and also take care of applying one shot modifiers
    async fn process_hid_keycode(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        let magic = self.keymap.magic_config();
        self.process_hid_keycode_resolved(magic.resolve_keycode(key), magic.resolve_modifiers(mods), event)
            .await;
    }

    async fn process_hid_keycode_resolved(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        #[cfg(feature = "passkey_entry")]
        if self.passkey_entry_state.is_active() {
            use crate::ble::passkey::{PASSKEY_RESPONSE, PasskeyAction};

            // In passkey mode: capture on release only (prevents Enter release leaking)
            if !event.pressed {
                self.unregister_key(key, mods, event);
                match self.passkey_entry_state.handle_key(key) {
                    PasskeyAction::Submitted(passkey) => {
                        info!("[passkey] Submitting passkey");
                        PASSKEY_RESPONSE.signal(Some(passkey));
                    }
                    PasskeyAction::Cancelled => {
                        info!("[passkey] Cancelled");
                        PASSKEY_RESPONSE.signal(None);
                    }
                    _ => {
                        // Ignore other states
                    }
                }
            }
            return;
        }

        // Ergohaven builds use this sequence for the emitted chord in either Universal platform mode.
        let control_space =
            cfg!(feature = "universal_symbols") && key == HidKeyCode::Space && mods == ModifierCombination::LCTRL;
        let before = self.resolve_modifiers(event.pressed);
        let mut paced_press = false;
        if event.pressed {
            let held = self.keyboard_report_keycodes();
            self.register_key(key, mods, event);
            let after = self.resolve_modifiers(true);
            if mods.into_bits() != 0 && after != before {
                // Establish shortcut modifiers before macOS dispatches the key-down.
                self.send_keyboard_report_with_keys(after, held).await;
                if control_space
                    && after == mods
                    && !held.contains(&(key as u8))
                    && let Some(registered) = self.registered.last_mut().filter(|k| k.keycode == key)
                {
                    registered.paced_layout_switch = true;
                    paced_press = true;
                    Timer::after_millis(MACOS_LAYOUT_CONTROL_LEAD_MS).await;
                }
            }
        } else {
            let paced_keys = if control_space && before == mods {
                let released = RegisteredKey::new(event.source, key, mods);
                self.registered
                    .iter()
                    .any(|k| k.paced_layout_switch && k.matches(&released))
                    .then(|| self.keyboard_report_keycodes())
            } else {
                None
            };
            self.unregister_key(key, mods, event);
            let after = self.resolve_modifiers(false);
            if mods.into_bits() != 0 && before != after {
                if let Some(held) = paced_keys
                    && after.into_bits() == 0
                    && !self.keyboard_report_keycodes().contains(&(key as u8))
                {
                    // Release synthetic Ctrl first while the host still sees Space down.
                    self.send_keyboard_report_with_keys(after, held).await;
                    Timer::after_millis(MACOS_LAYOUT_SPACE_RELEASE_MS).await;
                } else {
                    // Release the key while its shortcut modifiers are still held.
                    self.send_keyboard_report(before).await;
                }
            }
        }

        self.send_keyboard_report_with_resolved_modifiers(event.pressed).await;
        if paced_press {
            // A queued key-up must not shorten the chord on a quick tap.
            Timer::after_millis(MACOS_LAYOUT_CHORD_HOLD_MS).await;
        }
    }

    // Process action special keys
    async fn process_action_special(&mut self, key: SpecialKey, event: KeyboardEvent) {
        match key {
            SpecialKey::GraveEscape => {
                let hid_keycode = if self.held_modifiers().into_bits() == 0 {
                    HidKeyCode::Escape
                } else {
                    HidKeyCode::Grave
                };
                self.process_hid_keycode(hid_keycode, ModifierCombination::new(), event)
                    .await;
            }
            SpecialKey::Repeat => {
                debug!("Repeat last key code: {:?} , {:?}", self.last_key_code, event);
                let key = self.last_key_code;
                self.process_action_key(key, ModifierCombination::new(), event).await;
            }
            _ => warn!("SpecialKey variant not supported: {:?}", key),
        };
    }

    async fn process_action_keyboard_control(&mut self, keyboard_control: KeyboardAction, event: KeyboardEvent) {
        match keyboard_control {
            KeyboardAction::CapsWordToggle => {
                // Handle Caps Word
                if event.pressed {
                    self.caps_word.toggle();
                };
            }
            KeyboardAction::ComboOn => self.combo_on = true,
            KeyboardAction::ComboOff => self.combo_on = false,
            KeyboardAction::ComboToggle => {
                if event.pressed {
                    self.combo_on = !self.combo_on;
                }
            }
            KeyboardAction::Bootloader => {
                // When releasing the key, process the boot action
                if !event.pressed {
                    #[cfg(all(feature = "storage", any(feature = "vial", feature = "ergohaven_rynk")))]
                    crate::storage::flush_staged_writes().await;
                    boot::jump_to_bootloader();
                }
            }
            KeyboardAction::Reboot => {
                // When releasing the key, process the boot action
                if !event.pressed {
                    #[cfg(all(feature = "storage", any(feature = "vial", feature = "ergohaven_rynk")))]
                    crate::storage::flush_staged_writes().await;
                    boot::reboot_keyboard();
                }
            }
            #[cfg(feature = "storage")]
            KeyboardAction::ClearEeprom => {
                // When releasing the key, reset the storage — the same operation
                // `ViaCommand::EepromReset` performs from the host side
                if !event.pressed {
                    crate::storage::reset().await;
                }
            }

            _ => warn!("KeyboardAction: {:?} is not supported yet", keyboard_control),
        }
    }

    // Process action key
    /// Universal HID keyboard-key pipeline: `Again` resolution, last-key/caps-word
    /// bookkeeping, dispatch (a `HidKeyCode` may alias to consumer/system/mouse), and one-shot post.
    async fn process_action_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        self.process_action_key_with_caps_word_key(key, key, mods, event).await;
    }

    /// Process a physical HID key while using another key's Caps Word semantics.
    /// Russian letters live on punctuation HID positions but must continue and shift Caps Word.
    async fn process_action_key_with_caps_word_key(
        &mut self,
        mut key: HidKeyCode,
        mut caps_word_key: HidKeyCode,
        mods: ModifierCombination,
        event: KeyboardEvent,
    ) {
        let magic = self.keymap.magic_config();
        key = magic.resolve_keycode(key);
        caps_word_key = magic.resolve_keycode(caps_word_key);
        let mods = magic.resolve_modifiers(mods);

        // Process `Again` key first.
        // Not all platform support `Again` key, so we manually repeat it for users.
        if key == HidKeyCode::Again {
            debug!("Repeat(Again) last key code: {:?} , {:?}", self.last_key_code, event);
            key = self.last_key_code;
            if caps_word_key == HidKeyCode::Again {
                caps_word_key = key;
            }
        }

        #[cfg(feature = "ergohaven_delayed_english")]
        self.finish_english_fallback_for_key(key, event.pressed).await;
        #[cfg(feature = "ergohaven_language_helpers")]
        self.finish_ruen_word(key, event.pressed).await;

        // Pre-check
        if event.pressed {
            // Record last press time, only for the simple key
            if key.is_simple_key() {
                self.last_press_time = Instant::now();
            }

            // Update last key code
            if key != HidKeyCode::Again && self.last_key_code != key {
                debug!(
                    "Last key code changed from {:?} to {:?}(pressed: {:?})",
                    self.last_key_code, key, event.pressed
                );
                self.last_key_code = key;
            }

            // Check Caps Word
            self.caps_word.check(caps_word_key);
        }

        // `WM` modifiers on a consumer, system or mouse key can't ride in that key's
        // report, so they are a modifier action at this position, held around the key.
        let is_basic_keyboard_key = key.is_keyboard_key();
        let hold_mods = !is_basic_keyboard_key && mods.into_bits() != 0;
        if hold_mods && event.pressed {
            self.register_key(HidKeyCode::No, mods, event);
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        if let Some(consumer) = key.process_as_consumer() {
            self.process_action_consumer_control(consumer, event).await;
        } else if let Some(system_control) = key.process_as_system_control() {
            self.process_action_system_control(system_control, event).await;
        } else if key.is_mouse_key() {
            self.process_action_mouse(key, event).await;
        } else {
            self.process_hid_keycode_resolved(key, mods, event).await;
        }
        if hold_mods && !event.pressed {
            self.unregister_key(HidKeyCode::No, mods, event);
            self.send_keyboard_report_with_resolved_modifiers(false).await;
        }

        // Consume any pending one-shot; on quick-release of a basic key, re-send the report.
        let quick_release = self.keymap.one_shot_modifiers_config().quick_release;
        let osm_consumed = self.update_osm(event);
        if quick_release && osm_consumed && is_basic_keyboard_key && event.pressed {
            self.send_keyboard_report_with_resolved_modifiers(true).await;
        }
        self.update_osl(event);
    }

    /// Process layer switch action.
    fn process_action_layer_switch(&mut self, layer_num: u8, event: KeyboardEvent) {
        // Change layer state only when the key's state is changed
        if event.pressed {
            self.keymap.activate_layer(layer_num);
        } else {
            self.keymap.deactivate_layer(layer_num);
        }
    }

    /// Process consumer control action. Consumer control keys are keys in hid consumer page, such as media keys.
    async fn process_action_consumer_control(&mut self, key: ConsumerKey, event: KeyboardEvent) {
        self.media_report.usage_id = if event.pressed { key.into() } else { 0 };

        self.send_media_report().await;
    }

    /// Process system control action. System control keys are keys in system page, such as power key.
    async fn process_action_system_control(&mut self, key: SystemControlKey, event: KeyboardEvent) {
        if event.pressed {
            self.system_control_report.usage_id = key as u8;
            self.send_system_control_report().await;
        } else {
            self.system_control_report.usage_id = 0;
            self.send_system_control_report().await;
        }
    }

    /// Process mouse key action with acceleration support.
    async fn process_action_mouse(&mut self, key: HidKeyCode, event: KeyboardEvent) {
        let action = {
            let config = self.keymap.mouse_key_config();
            self.mouse.process(key, event.pressed, &config)
        };

        // Sync button state to keymap for conditional layer / fork consumers
        self.keymap.set_mouse_buttons(self.mouse.report.buttons);

        if let MouseAction::SendReport = action {
            self.send_mouse_report().await;
        }
    }

    /// Fire pending mouse repeats: recalculate movement with acceleration,
    /// send the report, and schedule the next repeat.
    async fn fire_mouse_repeat(&mut self) {
        let report = {
            let config = self.keymap.mouse_key_config();
            self.mouse.fire_repeats(&config)
        };

        if let Some(report) = report {
            self.keymap.set_mouse_buttons(self.mouse.report.buttons);
            self.send_report(Report::MouseReport(report)).await;
            yield_now().await;
        }
    }

    /// Run the macro op that is due. One op per call, so `run()` handles a queued
    /// key event before the next op: the macro and the user's keys interleave.
    async fn fire_macro(&mut self) {
        if self.macro_due > Instant::now() {
            return;
        }
        let Some(op) = self.keymap.macros(|m| m.next_op()) else {
            return;
        };
        // Every op registers under the macro identity, never the trigger key's.
        let press = KeyboardEvent {
            source: KeyboardEventSource::Macro,
            pressed: true,
        };
        let release = KeyboardEvent {
            pressed: false,
            ..press
        };
        match op {
            // Held for the same 10ms as a tap-hold's tap.
            MacroOp::Tap(action) => self.process_key_action_tap(action, press).await,
            MacroOp::Press(action) => self.process_key_action_normal(action, press).await,
            MacroOp::Release(action) => self.process_key_action_normal(action, release).await,
            // Two reports whose modifiers are the character's own shift and nothing
            // else, so held modifiers never change what a text macro types.
            MacroOp::Char(c) => {
                let (key, shift) = from_ascii(c);
                let modifiers = ModifierCombination::new().with_left_shift(shift);
                self.register_key(key, ModifierCombination::new(), press);
                self.send_keyboard_report(modifiers).await;
                Timer::after_millis(10).await;
                self.unregister_key(key, ModifierCombination::new(), release);
                self.send_keyboard_report(modifiers).await;
                // The text ends here
                if !matches!(self.keymap.macros(|m| m.peek_op()), Some(MacroOp::Char(_))) {
                    Timer::after_millis(10).await;
                    self.send_keyboard_report_with_resolved_modifiers(false).await;
                }
                if shift {
                    self.macro_due = Instant::now() + Duration::from_millis(10);
                }
            }
            MacroOp::Delay(ms) => self.macro_due = Instant::now() + Duration::from_millis(ms as u64),
            // The halves split at the first one; a later one does nothing.
            MacroOp::PauseForRelease => {}
        }
    }

    /// Send the keyboard report with resolved modifiers to the host.
    pub(crate) async fn send_keyboard_report_with_resolved_modifiers(&mut self, pressed: bool) {
        let modifiers = self.resolve_modifiers(pressed);
        self.send_keyboard_report(modifiers).await;
    }

    fn keyboard_report_keycodes(&self) -> [u8; 6] {
        let mut keycodes = [0u8; 6];
        let mut n = 0;
        let keys = self
            .registered
            .iter()
            .map(|k| k.keycode)
            .filter(|&key| key != HidKeyCode::No);
        #[cfg(feature = "split")]
        let keys = keys.chain(self.pointing_key);
        for key in keys {
            let code = key as u8;
            if !keycodes[..n].contains(&code) {
                keycodes[n] = code;
                n += 1;
                if n == keycodes.len() {
                    break;
                }
            }
        }
        keycodes
    }

    /// Send the keyboard report for the held keycodes with exactly `modifiers`.
    ///
    /// Multiple slots can hold the same HID usage, but the host only tracks
    /// each usage as up or down, so duplicates are collapsed to the first slot
    /// that holds them. This keeps the shared usage down until the last holder
    /// releases it.
    async fn send_keyboard_report(&self, modifiers: ModifierCombination) {
        self.send_keyboard_report_with_keys(modifiers, self.keyboard_report_keycodes())
            .await;
    }

    async fn send_keyboard_report_with_keys(&self, modifiers: ModifierCombination, keycodes: [u8; 6]) {
        info!(
            "Sending keyboard report, modifiers: {:?}, keycodes: {:?}",
            modifiers, keycodes
        );
        let report = KeyboardReport {
            modifier: modifiers.into_bits(),
            reserved: 0,
            leds: LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed),
            keycodes,
        };
        self.send_report(Report::KeyboardReport(report)).await;

        // Yield once after sending the report to channel
        yield_now().await;
    }

    #[cfg(feature = "universal_symbols")]
    async fn process_universal_symbols_user_action(&mut self, user_id: u8, event: KeyboardEvent) -> bool {
        if !event.pressed {
            return false;
        }

        #[cfg(feature = "ergohaven_delayed_english")]
        if crate::universal_symbols::RussianLetter::from_user_id(user_id).is_some() {
            self.restore_english_fallback().await;
        }
        #[cfg(feature = "ergohaven_language_helpers")]
        self.sync_ruen_host_layout();
        #[cfg(feature = "ergohaven_language_helpers")]
        let host_layout = None;
        #[cfg(not(feature = "ergohaven_language_helpers"))]
        let host_layout = crate::host_data::snapshot().layout;
        #[cfg(feature = "ergohaven_delayed_english")]
        let previous_fallback = self.english_fallback;
        #[cfg(all(feature = "ergohaven_delayed_english", not(feature = "ergohaven_language_helpers")))]
        let host_layout = if self.english_fallback.is_some() {
            // Consume observations without letting host notification latency end fallback.
            self.universal_symbols.observe_host_layout(host_layout);
            None
        } else {
            host_layout
        };
        #[cfg(feature = "ergohaven_delayed_english")]
        if matches!(
            user_id,
            crate::universal_symbols::USER_SET_ENGLISH
                | crate::universal_symbols::USER_SET_RUSSIAN
                | crate::universal_symbols::USER_TOGGLE
        ) {
            self.english_fallback = None;
        }
        #[cfg(all(any(feature = "vial", feature = "ergohaven_rynk"), feature = "storage"))]
        let previous_platform = self.universal_symbols.platform();
        let previous_state = self.universal_symbols;
        let Some(command) = self.universal_symbols.handle(user_id, host_layout) else {
            return false;
        };
        let platform = self.universal_symbols.platform();
        #[cfg(all(any(feature = "vial", feature = "ergohaven_rynk"), feature = "storage"))]
        if platform != previous_platform {
            crate::storage::store_unchecked(crate::storage::StorageItem::UniversalSymbolsPlatform(
                platform == crate::universal_symbols::Platform::Mac,
            ))
            .await;
        }

        match command {
            crate::universal_symbols::Command::None => false,
            crate::universal_symbols::Command::SwitchLayout => {
                let sent = self.send_universal_symbols_layout_switch(platform).await;
                if !sent {
                    self.universal_symbols = previous_state;
                    #[cfg(feature = "ergohaven_delayed_english")]
                    {
                        self.english_fallback = previous_fallback;
                    }
                }
                sent
            }
            crate::universal_symbols::Command::Type(resolved) => {
                #[cfg(feature = "ergohaven_delayed_english")]
                let delayed = resolved.temporary_layout_switch
                    && self.universal_symbols.layout() == crate::universal_symbols::HostLayout::Russian;
                #[cfg(not(feature = "ergohaven_delayed_english"))]
                let delayed = false;
                if resolved.temporary_layout_switch {
                    if !self.send_universal_symbols_layout_switch(platform).await && delayed {
                        return false;
                    }
                    #[cfg(feature = "ergohaven_delayed_english")]
                    if delayed {
                        self.universal_symbols
                            .set_layout(crate::universal_symbols::HostLayout::English);
                    }
                }
                self.send_universal_symbols_tap(resolved.stroke.keycode, resolved.stroke.modifiers)
                    .await;
                if resolved.temporary_layout_switch && !delayed {
                    self.send_universal_symbols_layout_switch(platform).await;
                }
                #[cfg(feature = "ergohaven_delayed_english")]
                if delayed {
                    self.english_fallback = Some(Instant::now() + Duration::from_millis(500));
                } else {
                    self.extend_english_fallback(user_id);
                }
                true
            }
            crate::universal_symbols::Command::TypeRussianLetter(keycode) => {
                #[cfg(feature = "ergohaven_window_switching")]
                self.cancel_window_switch().await;
                let mut letter_event = event;
                self.process_action_key_with_caps_word_key(
                    keycode,
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    letter_event,
                )
                .await;
                Timer::after_millis(10).await;
                letter_event.pressed = false;
                self.process_action_key_with_caps_word_key(
                    keycode,
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    letter_event,
                )
                .await;
                true
            }
        }
    }

    #[cfg(feature = "universal_symbols")]
    async fn send_universal_symbols_layout_switch(&mut self, platform: crate::universal_symbols::Platform) -> bool {
        #[cfg(feature = "ergohaven_window_switching")]
        self.cancel_window_switch().await;
        let Some((pressed_keys, released_keys)) = self.universal_symbols_key_reports(HidKeyCode::Space) else {
            warn!("Universal Symbols: no free 6KRO slot for layout switch");
            return false;
        };
        let modifier = match platform {
            crate::universal_symbols::Platform::Pc => ModifierCombination::LGUI,
            crate::universal_symbols::Platform::Mac => ModifierCombination::LCTRL,
        };

        if cfg!(any(feature = "vial", feature = "ergohaven_rynk"))
            && platform == crate::universal_symbols::Platform::Mac
        {
            // Ctrl releases first while Space remains held.
            self.send_universal_symbols_report(modifier, released_keys).await;
            Timer::after_millis(MACOS_LAYOUT_CONTROL_LEAD_MS).await;
            self.send_universal_symbols_report(modifier, pressed_keys).await;
            Timer::after_millis(MACOS_LAYOUT_CHORD_HOLD_MS).await;
            self.send_universal_symbols_report(ModifierCombination::new(), pressed_keys)
                .await;
            Timer::after_millis(MACOS_LAYOUT_SPACE_RELEASE_MS).await;
            self.send_universal_symbols_report(ModifierCombination::new(), released_keys)
                .await;
        } else {
            self.send_universal_symbols_report(modifier, pressed_keys).await;
            Timer::after_millis(10).await;
            self.send_universal_symbols_report(modifier, released_keys).await;
            self.send_universal_symbols_report(ModifierCombination::new(), released_keys)
                .await;
        }
        // This fixed settle wait does not confirm that the host switched sources.
        Timer::after_millis(50).await;
        self.send_keyboard_report_with_resolved_modifiers(false).await;
        true
    }

    #[cfg(feature = "universal_symbols")]
    async fn send_universal_symbols_tap(&mut self, keycode: HidKeyCode, modifiers: ModifierCombination) {
        #[cfg(feature = "ergohaven_window_switching")]
        self.cancel_window_switch().await;
        let Some((pressed_keys, released_keys)) = self.universal_symbols_key_reports(keycode) else {
            warn!("Universal Symbols: no free 6KRO slot for {:?}", keycode);
            return;
        };

        self.send_universal_symbols_report(modifiers, pressed_keys).await;
        Timer::after_millis(10).await;
        self.send_universal_symbols_report(ModifierCombination::new(), released_keys)
            .await;
        self.send_keyboard_report_with_resolved_modifiers(false).await;
    }

    #[cfg(feature = "universal_symbols")]
    fn universal_symbols_key_reports(&self, keycode: HidKeyCode) -> Option<([HidKeyCode; 6], [HidKeyCode; 6])> {
        let mut pressed = self.held_keycodes();
        let index = pressed.iter().position(|key| *key == HidKeyCode::No)?;
        pressed[index] = keycode;
        Some((pressed, self.held_keycodes()))
    }

    #[cfg(feature = "universal_symbols")]
    async fn send_universal_symbols_report(&self, modifiers: ModifierCombination, keycodes: [HidKeyCode; 6]) {
        self.send_report(Report::KeyboardReport(KeyboardReport {
            modifier: modifiers.into_bits(),
            reserved: 0,
            leds: LOCK_LED_STATES.load(core::sync::atomic::Ordering::Relaxed),
            keycodes: keycodes.map(|key| key as u8),
        }))
        .await;
        yield_now().await;
    }

    /// Send system control report if needed
    pub(crate) async fn send_system_control_report(&mut self) {
        self.send_report(Report::SystemControlReport(self.system_control_report))
            .await;
        self.system_control_report.usage_id = 0;
        yield_now().await;
    }

    /// Send media report if needed
    pub(crate) async fn send_media_report(&mut self) {
        self.send_report(Report::MediaKeyboardReport(self.media_report)).await;
        self.media_report.usage_id = 0;
        yield_now().await;
    }

    /// Send mouse report. Rate is implicitly bounded by the repeat interval
    /// for movement/wheel, but button events are sent immediately.
    pub(crate) async fn send_mouse_report(&mut self) {
        self.send_report(Report::MouseReport(self.mouse.get_report())).await;
        yield_now().await;
    }

    /// Register a pressed key.
    fn register_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        if key == HidKeyCode::No && mods.into_bits() == 0 {
            return;
        }
        let key = RegisteredKey::new(event.source, key, mods);
        // A press repeated without a release (a lost release, or a macro pressing a
        // key twice) replaces the old entry.
        self.registered.retain(|k| !k.matches(&key));
        // The boot report has six keycode slots.
        let keys = self.registered.iter().filter(|k| k.keycode != HidKeyCode::No).count();
        if (key.keycode != HidKeyCode::No && keys >= 6) || self.registered.is_full() {
            warn!("Keyboard report full, dropped {:?}", key.keycode);
        } else {
            // `KeyWithModifier` modifiers apply only until the next press.
            for k in self.registered.iter_mut().filter(|k| k.keycode != HidKeyCode::No) {
                #[cfg(feature = "ergohaven_window_switching")]
                if k.window_switch_key {
                    continue;
                }
                k.mods = ModifierCombination::new();
                k.paced_layout_switch = false;
            }
            let _ = self.registered.push(key);
            if key.keycode == HidKeyCode::No {
                // A modifier pressed after a fork fired is not suppressed by it.
                self.fork_keep_mask |= key.mods;
                publish_event(ModifierEvent {
                    modifier: self.held_modifiers(),
                });
            }
        }
    }

    /// Unregister a released key.
    fn unregister_key(&mut self, key: HidKeyCode, mods: ModifierCombination, event: KeyboardEvent) {
        let key = RegisteredKey::new(event.source, key, mods);
        self.registered.retain(|k| !k.matches(&key));
        if key.keycode == HidKeyCode::No {
            publish_event(ModifierEvent {
                modifier: self.held_modifiers(),
            });
        }
    }

    /// Modifiers held by modifier actions.
    fn held_modifiers(&self) -> ModifierCombination {
        self.registered
            .iter()
            .filter(|k| k.keycode == HidKeyCode::No)
            .fold(ModifierCombination::new(), |acc, k| acc | k.mods)
    }

    /// The keycode slots of the keyboard report, in press order.
    #[cfg(any(test, feature = "universal_symbols"))]
    fn held_keycodes(&self) -> [HidKeyCode; 6] {
        let mut keys = [HidKeyCode::No; 6];
        let held = self.registered.iter().filter(|k| k.keycode != HidKeyCode::No);
        for (slot, k) in keys.iter_mut().zip(held) {
            *slot = k.keycode;
        }
        keys
    }
}

#[derive(Clone, Copy, Debug)]
struct RegisteredKey {
    /// The source of the registered key.
    source: KeyboardEventSource,
    /// Pressed keycode, `No` for a modifier action.
    keycode: HidKeyCode,
    /// A modifier action's modifiers, or a `KeyWithModifier` key's.
    mods: ModifierCombination,
    /// This press introduced both LCtrl and Space with the macOS layout-switch pacing.
    paced_layout_switch: bool,
    /// Window-owned Tab (and reverse Shift), released together on cancellation.
    #[cfg(feature = "ergohaven_window_switching")]
    window_switch_key: bool,
}

impl RegisteredKey {
    /// A modifier keycode counts as a modifier action.
    fn new(source: KeyboardEventSource, key: HidKeyCode, mods: ModifierCombination) -> Self {
        Self {
            source,
            keycode: if key.is_modifier() { HidKeyCode::No } else { key },
            mods: mods | key.to_hid_modifiers(),
            paced_layout_switch: false,
            #[cfg(feature = "ergohaven_window_switching")]
            window_switch_key: false,
        }
    }

    /// Whether `event` refers to this entry. A macro's keys belong to nobody, so
    /// any event on the same key refers to them.
    fn matches(&self, event: &RegisteredKey) -> bool {
        // `KeyWithModifier` modifiers don't identify a key; a modifier action's modifiers do.
        let same_key = self.keycode == event.keycode && (self.keycode != HidKeyCode::No || self.mods == event.mods);
        match self.source {
            KeyboardEventSource::Macro => same_key,
            _ => self.source == event.source,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum KeyBehaviorDecision {
    // Clean holding buffer due to permissive hold is triggered
    CleanBuffer,
    // Skip key action processing and buffer key event
    Buffer,
    // Continue processing as normal key event
    Ignore,
    // Release current key
    Release,
    // Flow tap of current key is triggered
    FlowTap,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum HeldKeyDecision {
    // Ignore it
    Ignore,
    // Unilateral tap triggered
    UnilateralTap,
    // Flow tap triggered, all held morse keys should be triggered as tapping
    FlowTap,
    // Permissive hold triggered
    PermissiveHold,
    // Hold on other key press triggered
    HoldOnOtherKeyPress,
    // Used for the buffered key which is releasing now
    Release,
    // Releasing a key that is pressed before any keys in the buffer
    NotInBuffer,
    // The held key is a normal key,
    // It will always be added to the decision list, and the decision will be made later
    Normal,
}

#[cfg(test)]
mod test {

    use embassy_time::Duration;
    use rmk_types::action::{KeyAction, TouchAction, TouchGesture};
    use rmk_types::fork::{Fork, ForkOptions};
    use rmk_types::modifier::ModifierCombination;
    use rmk_types::morse::{MorseMode, MorseProfile};

    use super::*;
    use crate::config::{BehaviorConfig, ForksConfig, PositionalConfig};
    use crate::event::{KeyPos, KeyboardEvent, KeyboardEventSource, TouchPos};
    use crate::test_support::test_block_on as block_on;
    use crate::{a, k, layer, mo, th, thp};

    #[rustfmt::skip]
    pub const fn get_keymap() -> [[[KeyAction; 14]; 5]; 2] {
        [
            layer!([
                [k!(Grave), k!(Kc1), k!(Kc2), k!(Kc3), k!(Kc4), k!(Kc5), k!(Kc6), k!(Kc7), k!(Kc8), k!(Kc9), k!(Kc0), k!(Minus), k!(Equal), k!(Backspace)],
                [k!(Tab), k!(Q), k!(W), k!(E), k!(R), k!(T), k!(Y), k!(U), k!(I), k!(O), k!(P), k!(LeftBracket), k!(RightBracket), k!(Backslash)],
                [k!(Escape), thp!(A, LShift, 0), th!(S, LGui), k!(D), k!(F), k!(G), k!(H), k!(J), k!(K), k!(L), k!(Semicolon), k!(Quote), a!(No), k!(Enter)],
                [k!(LShift), k!(Z), k!(X), k!(C), k!(V), k!(B), k!(N), k!(M), k!(Comma), k!(Dot), k!(Slash), a!(No), a!(No), k!(RShift)],
                [k!(LCtrl), k!(LGui), k!(LAlt), a!(No), a!(No), k!(Space), a!(No), a!(No), a!(No), mo!(1), k!(RAlt), a!(No), k!(RGui), k!(RCtrl)]
            ]),
            layer!([
                [k!(Grave), k!(F1), k!(F2), k!(F3), k!(F4), k!(F5), k!(F6), k!(F7), k!(F8), k!(F9), k!(F10), k!(F11), k!(F12), k!(Delete)],
                [a!(No), a!(Transparent), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No)],
                [k!(CapsLock), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No)],
                [a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), k!(Up)],
                [a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), a!(No), k!(Left), a!(No), k!(Down), k!(Right)]
            ]),
        ]
    }

    fn create_test_keyboard_with_config(mut config: BehaviorConfig) -> Keyboard<'static> {
        // `get_keymap`'s tap-hold at (row 2, col 1) references profile index 0.
        // Populate it unless the caller supplied its own table.
        if config.morse.profiles.is_empty() {
            let _ = config.morse.profiles.push(MorseProfile::new(
                Some(true),
                Some(MorseMode::PermissiveHold),
                None,
                None,
            ));
        }
        // Box::leak is acceptable in tests: nextest runs each #[test] in its own process,
        // so the leaked memory is reclaimed when the process exits.
        let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key_config: &'static PositionalConfig<5, 14> = Box::leak(Box::new(PositionalConfig::default()));
        let data = Box::leak(Box::new(crate::keymap::KeymapData::new(get_keymap())));
        let keymap = block_on(KeyMap::new(data, behavior_config, per_key_config));
        let keymap_ref = Box::leak(Box::new(keymap));

        Keyboard::new(keymap_ref)
    }

    fn create_test_keyboard() -> Keyboard<'static> {
        create_test_keyboard_with_config(BehaviorConfig::default())
    }

    #[cfg(feature = "split")]
    #[test]
    fn text_scroll_does_not_displace_held_keys_in_a_full_report() {
        let mut keyboard = create_test_keyboard();
        let held = [
            HidKeyCode::A,
            HidKeyCode::B,
            HidKeyCode::C,
            HidKeyCode::D,
            HidKeyCode::E,
            HidKeyCode::F,
        ];
        for (col, key) in held.into_iter().enumerate() {
            keyboard.register_key(key, ModifierCombination::new(), KeyboardEvent::key(0, col as u8, true));
        }

        keyboard.pointing_key = Some(HidKeyCode::Right);
        assert_eq!(keyboard.keyboard_report_keycodes(), held.map(|key| key as u8));
        keyboard.pointing_key = None;
        assert_eq!(keyboard.keyboard_report_keycodes(), held.map(|key| key as u8));
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    #[test]
    fn phenom_layer_cycling_skips_no_and_preserves_press_release_lookup() {
        block_on(async {
            let mut layers = [[[KeyAction::No; 2]]; 16];
            layers[0][0] = [KeyAction::Single(Action::User(52)), KeyAction::Single(Action::User(53))];
            for layer in [1, 4, 15] {
                layers[layer][0] = [KeyAction::Transparent; 2];
            }
            let mut data = crate::keymap::KeymapData::new(layers);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 2>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            for (col, expected) in [(0, 1), (0, 4), (0, 15), (0, 0), (1, 15), (1, 4), (1, 1), (1, 0)] {
                keyboard.process_inner(KeyboardEvent::key(0, col, true)).await;
                assert_eq!(keymap.active_layer(), expected);
                keyboard.process_inner(KeyboardEvent::key(0, col, false)).await;
                assert_eq!(keymap.active_layer(), expected, "release must not cycle");
            }
            assert_eq!(
                keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 5),
                KeyAction::No,
                "cycling must preserve explicit No bindings"
            );
        });
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    #[test]
    fn phenom_layer_cycling_replaces_active_mask_and_preserves_default() {
        block_on(async {
            let mut data = crate::keymap::KeymapData::<1, 1, 16>::new([[[KeyAction::Single(Action::User(52))]]; 16]);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            keymap.set_default_layer(5);
            keymap.activate_layer(3);
            keymap.activate_layer(15);
            keyboard
                .process_key_action_normal(Action::User(52), KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keymap.get_default_layer(), 5);
            assert_eq!(keymap.active_layer(), 5);
            assert!(!keymap.is_layer_active(3));
            assert!(!keymap.is_layer_active(15));
            keymap.set_default_layer(0);
            for expected in 1..16 {
                keyboard
                    .process_key_action_normal(Action::User(52), KeyboardEvent::key(0, 0, true))
                    .await;
                assert_eq!(keymap.active_layer(), expected);
            }
            keyboard
                .process_key_action_normal(Action::User(52), KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keymap.active_layer(), 0);
        });
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    #[test]
    fn phenom_layer_cycling_uses_encoder_direction_and_synthetic_sources() {
        use rmk_types::action::EncoderAction;

        use crate::input_device::rotary_encoder::Direction;
        block_on(async {
            let next = KeyAction::Single(Action::User(52));
            let prev = KeyAction::Single(Action::User(53));
            let encoders = [
                EncoderAction {
                    clockwise: next,
                    counter_clockwise: prev,
                },
                EncoderAction {
                    clockwise: KeyAction::No,
                    counter_clockwise: KeyAction::No,
                },
                EncoderAction {
                    clockwise: KeyAction::Transparent,
                    counter_clockwise: KeyAction::Transparent,
                },
            ];
            let mut data = crate::keymap::KeymapData::<1, 1, 3, 1>::new_with_encoder(
                [[[KeyAction::No]]; 3],
                encoders.map(|a| [a]),
            );
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            for (direction, expected) in [
                (Direction::Clockwise, 2),
                (Direction::Clockwise, 0),
                (Direction::CounterClockwise, 2),
                (Direction::CounterClockwise, 0),
            ] {
                keyboard
                    .process_inner(KeyboardEvent::rotary_encoder(0, direction, true))
                    .await;
                keyboard
                    .process_inner(KeyboardEvent::rotary_encoder(0, direction, false))
                    .await;
                assert_eq!(keymap.active_layer(), expected);
            }
            keyboard
                .process_key_action_normal(
                    Action::User(52),
                    KeyboardEvent {
                        pressed: true,
                        source: KeyboardEventSource::Macro,
                    },
                )
                .await;
            assert_eq!(
                keymap.active_layer(),
                1,
                "macro actions have no physical position to filter"
            );
        });
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    #[test]
    fn phenom_layer_cycling_nonzero_default_changes_visible_layer_on_every_press() {
        block_on(async {
            let mut data = crate::keymap::KeymapData::<1, 2, 5>::new(
                [[[KeyAction::Single(Action::User(52)), KeyAction::Single(Action::User(53))]]; 5],
            );
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 2>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            keymap.set_default_layer(2);
            for (col, expected) in [(0, 3), (0, 4), (0, 2), (1, 4), (1, 3), (1, 2)] {
                keyboard.process_inner(KeyboardEvent::key(0, col, true)).await;
                assert_eq!(keymap.active_layer(), expected);
                keyboard.process_inner(KeyboardEvent::key(0, col, false)).await;
                assert_eq!(keymap.active_layer(), expected);
                assert_eq!(keymap.get_default_layer(), 2);
            }
        });
    }

    #[cfg(feature = "ergohaven_layer_cycling")]
    #[test]
    fn phenom_layer_cycling_releases_one_shot_layer_ownership() {
        block_on(async {
            let mut data = crate::keymap::KeymapData::<1, 1, 3>::new([[[KeyAction::Single(Action::User(52))]]; 3]);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut keyboard = Keyboard::new(&keymap);
            keyboard.process_action_osl(1, KeyboardEvent::key(0, 0, true)).await;
            keyboard.process_action_osl(1, KeyboardEvent::key(0, 0, false)).await;
            for expected in [2, 0, 1] {
                keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
                keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
                assert_eq!(keymap.active_layer(), expected);
            }
            keyboard.osl_deadline = Some(Instant::now());
            keyboard.fire_oneshot_timeout().await;
            assert_eq!(
                keymap.active_layer(),
                1,
                "old OSL timeout must not clear the manual layer"
            );
            keyboard.update_osl(KeyboardEvent::key(0, 0, false));
            assert_eq!(
                keymap.active_layer(),
                1,
                "old OSL release must not clear the manual layer"
            );
        });
    }

    async fn force_timeout_first_hold(keyboard: &mut Keyboard<'static>) {
        let key = keyboard.next_buffered_key().unwrap();
        embassy_time::Timer::at(key.timeout_time).await;
        keyboard.fire_buffered_key_timeout(key).await;
    }

    /// Set the layer-0 action of the key at `(row, col)`.
    #[cfg(all(any(feature = "vial", feature = "ergohaven_rynk"), feature = "universal_symbols"))]
    fn set_key_action(keyboard: &mut Keyboard<'static>, row: u8, col: u8, action: KeyAction) {
        keyboard
            .keymap
            .set_action_at(KeyboardEventSource::key_pos(col, row), 0, action);
    }

    fn create_test_keyboard_with_forks(fork1: Fork, fork2: Fork) -> Keyboard<'static> {
        let mut cfg = ForksConfig::default();
        let _ = cfg.forks.push(fork1);
        let _ = cfg.forks.push(fork2);
        create_test_keyboard_with_config(BehaviorConfig {
            fork: cfg,
            ..BehaviorConfig::default()
        })
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_word_returns_to_russian_before_each_word_separator() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{
                Command, Platform, USER_RUSSIAN_LETTER_START, USER_SET_RUSSIAN, USER_TOGGLE_MACOS,
            };
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            for platform in [Platform::Pc, Platform::Mac] {
                if keyboard.universal_symbols.platform() != platform {
                    keyboard.universal_symbols.handle(USER_TOGGLE_MACOS, None);
                }
                for separator in [
                    HidKeyCode::Space,
                    HidKeyCode::Enter,
                    HidKeyCode::Escape,
                    HidKeyCode::Minus,
                ] {
                    keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_key_action_normal(Action::User(56), KeyboardEvent::key(0, 0, true))
                        .await;
                    keyboard
                        .process_key_action_normal(Action::User(56), KeyboardEvent::key(0, 0, false))
                        .await;
                    assert_eq!(
                        keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                        Some(Command::None),
                        "LG_WORD switches Russian to English"
                    );
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_action_key(
                            HidKeyCode::A,
                            ModifierCombination::new(),
                            KeyboardEvent::key(0, 1, true),
                        )
                        .await;
                    let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                        panic!("keyboard report");
                    };
                    assert_eq!((report.modifier, report.keycodes[0]), (0, HidKeyCode::A as u8));
                    keyboard
                        .process_action_key(
                            HidKeyCode::A,
                            ModifierCombination::new(),
                            KeyboardEvent::key(0, 1, false),
                        )
                        .await;
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_action_key(separator, ModifierCombination::new(), KeyboardEvent::key(0, 2, true))
                        .await;
                    assert!(matches!(
                        keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                        Some(Command::TypeRussianLetter(_))
                    ));
                    let mut last = None;
                    while let Ok(report) = USB_REPORT_CHANNEL.try_receive() {
                        let Report::KeyboardReport(report) = report.into_report() else {
                            panic!("keyboard report");
                        };
                        last = Some(report);
                    }
                    let last = last.expect("separator report after the layout switch");
                    assert_eq!(last.modifier, 0);
                    assert!(last.keycodes.contains(&(separator as u8)));
                    keyboard
                        .process_action_key(separator, ModifierCombination::new(), KeyboardEvent::key(0, 2, false))
                        .await;
                }
            }
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_word_honors_host_changes_without_reusing_a_stale_layout() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::HostLayout;
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            for host_returns_to_russian in [false, true] {
                crate::host_data::update_layout(1);
                let mut keyboard = create_test_keyboard();
                USB_REPORT_CHANNEL.clear();
                keyboard
                    .process_key_action_normal(Action::User(56), KeyboardEvent::key(0, 0, true))
                    .await;
                assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
                if host_returns_to_russian {
                    crate::host_data::update_layout(0);
                    crate::host_data::update_layout(1);
                } else {
                    crate::host_data::update_layout(1);
                }
                USB_REPORT_CHANNEL.clear();
                keyboard
                    .process_action_key(
                        HidKeyCode::Space,
                        ModifierCombination::new(),
                        KeyboardEvent::key(0, 1, true),
                    )
                    .await;
                let mut reports = 0;
                while let Ok(report) = USB_REPORT_CHANNEL.try_receive() {
                    let Report::KeyboardReport(report) = report.into_report() else {
                        panic!("keyboard report");
                    };
                    reports += 1;
                    if host_returns_to_russian {
                        assert_eq!(report.modifier, 0, "do not toggle a host that returned to Russian");
                    }
                }
                assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
                if host_returns_to_russian {
                    assert_eq!(reports, 1, "only the separator is needed");
                } else {
                    assert!(
                        reports > 1,
                        "the stale initial Russian report must not suppress the return switch"
                    );
                }
            }
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_word_consumes_one_shot_shift_and_enables_caps_word() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{Command, USER_RUSSIAN_LETTER_START, USER_SET_RUSSIAN};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            keyboard
                .process_action_osm(ModifierCombination::LSHIFT, KeyboardEvent::key(0, 3, true))
                .await;
            keyboard
                .process_action_osm(ModifierCombination::LSHIFT, KeyboardEvent::key(0, 3, false))
                .await;
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(56), KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::None)
            );
            assert!(keyboard.caps_word.is_active());
            assert!(keyboard.osm_state.value().is_none());
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 1, true),
                )
                .await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(
                (report.modifier, report.keycodes[0]),
                (ModifierCombination::LSHIFT.into_bits(), HidKeyCode::A as u8)
            );
            keyboard
                .process_action_key(
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 1, false),
                )
                .await;
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::Space,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 2, true),
                )
                .await;
            assert!(!keyboard.caps_word.is_active());
            assert!(matches!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::TypeRussianLetter(_))
            ));
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_mod_taps_toggle_and_holds_use_the_configured_tapping_term() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{Command, USER_RUSSIAN_LETTER_START};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut config = BehaviorConfig::default();
            config.morse.default_profile = MorseProfile::const_default().with_hold_timeout_ms(Some(50));
            let mut keyboard = create_test_keyboard_with_config(config);
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(57), KeyboardEvent::key(0, 0, true))
                .await;
            assert!(matches!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::TypeRussianLetter(_))
            ));
            keyboard
                .process_key_action_normal(Action::User(57), KeyboardEvent::key(0, 0, false))
                .await;
            assert!(matches!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::TypeRussianLetter(_))
            ));
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(57), KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::None)
            );
            Timer::after_millis(60).await;
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(57), KeyboardEvent::key(0, 0, false))
                .await;
            assert!(matches!(
                keyboard.universal_symbols.handle(USER_RUSSIAN_LETTER_START, None),
                Some(Command::TypeRussianLetter(_))
            ));
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_word_keeps_a_failed_return_pending_until_report_capacity_recovers() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{HostLayout, USER_SET_RUSSIAN};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let held = [
                HidKeyCode::A,
                HidKeyCode::B,
                HidKeyCode::C,
                HidKeyCode::D,
                HidKeyCode::E,
                HidKeyCode::F,
            ];
            for (index, key) in held.iter().enumerate() {
                keyboard.register_key(
                    *key,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, index as u8, true),
                );
            }
            keyboard
                .process_key_action_normal(Action::User(56), KeyboardEvent::key(3, 3, true))
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            assert!(!keyboard.caps_word.is_active());
            for (index, key) in held.iter().enumerate() {
                keyboard.unregister_key(
                    *key,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, index as u8, false),
                );
            }
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(56), KeyboardEvent::key(3, 3, true))
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            for (index, key) in held.iter().enumerate() {
                keyboard.register_key(
                    *key,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, index as u8, true),
                );
            }
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::Space,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 4, true),
                )
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            keyboard
                .process_action_key(
                    HidKeyCode::Space,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 4, false),
                )
                .await;
            keyboard.unregister_key(
                HidKeyCode::F,
                ModifierCombination::new(),
                KeyboardEvent::key(0, 5, false),
            );
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::Space,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 4, true),
                )
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_store_revert_runs_through_the_macro_playback_pipeline() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{HostLayout, USER_SET_RUSSIAN, USER_SYMBOL_START};
            static OPS: &[MacroOp] = &[
                MacroOp::Tap(Action::User(58)),
                MacroOp::Tap(Action::User(USER_SET_RUSSIAN)),
                MacroOp::Tap(Action::User(USER_SYMBOL_START)),
                MacroOp::Tap(Action::User(59)),
                MacroOp::Tap(Action::User(USER_SYMBOL_START)),
            ];
            static MACROS: &[&[MacroOp]] = &[OPS];
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            crate::host_data::update_layout(0);
            let mut keyboard = create_test_keyboard_with_config(BehaviorConfig {
                keyboard_macros: MACROS,
                ..BehaviorConfig::default()
            });
            keyboard
                .process_key_action_normal(Action::TriggerMacro(0), KeyboardEvent::key(0, 0, true))
                .await;
            keyboard.fire_macro().await;
            crate::host_data::update_layout(1);
            USB_REPORT_CHANNEL.clear();
            keyboard.fire_macro().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            USB_REPORT_CHANNEL.clear();
            keyboard.fire_macro().await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(report.keycodes[0], HidKeyCode::Slash as u8);
            USB_REPORT_CHANNEL.clear();
            keyboard.fire_macro().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            USB_REPORT_CHANNEL.clear();
            keyboard.fire_macro().await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(report.keycodes[0], HidKeyCode::Dot as u8);
            keyboard.fire_macro().await;
            assert!(!keyboard.keymap.macros(|m| m.is_playing()));
        });
    }

    #[cfg(feature = "ergohaven_language_helpers")]
    #[test]
    fn phenom_language_store_revert_protects_macros_and_delays_host_resynchronization() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{USER_SET_ENGLISH, USER_SET_RUSSIAN, USER_SYMBOL_START};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            crate::host_data::update_layout(0);
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols.handle(USER_SET_ENGLISH, Some(0));
            keyboard
                .process_key_action_normal(Action::User(58), KeyboardEvent::key(0, 0, true))
                .await;
            crate::host_data::update_layout(1);
            for restored in [false, true] {
                if restored {
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_universal_symbols_user_action(USER_SET_RUSSIAN, KeyboardEvent::key(0, 1, true))
                        .await;
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_key_action_normal(Action::User(59), KeyboardEvent::key(0, 0, true))
                        .await;
                }
                USB_REPORT_CHANNEL.clear();
                keyboard
                    .process_universal_symbols_user_action(USER_SYMBOL_START, KeyboardEvent::key(0, 2, true))
                    .await;
                let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                    panic!("keyboard report");
                };
                assert_eq!(
                    report.keycodes[0],
                    HidKeyCode::Dot as u8,
                    "STORE and the post-REVERT grace period must ignore host layout updates"
                );
            }
            Timer::after_millis(501).await;
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START, KeyboardEvent::key(0, 2, true))
                .await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(
                report.keycodes[0],
                HidKeyCode::Slash as u8,
                "host resynchronization resumes after 500 ms"
            );
        });
    }

    #[cfg(all(
        feature = "ergohaven_window_switching",
        any(feature = "vial", feature = "ergohaven_rynk")
    ))]
    async fn assert_window_loop_releases_modifier(layer_change: bool) {
        use crate::channel::USB_REPORT_CHANNEL;
        let mut keyboard = create_test_keyboard();
        set_key_action(&mut keyboard, 0, 0, KeyAction::Single(Action::User(54)));
        let keymap = keyboard.keymap;
        crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
        USB_REPORT_CHANNEL.clear();
        let producer = async {
            crate::event::publish_event(KeyboardEvent::key(0, 0, true));
            for expected_tab in [false, true] {
                let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                    panic!("keyboard report");
                };
                assert_eq!(report.modifier, ModifierCombination::LALT.into_bits());
                assert_eq!(report.keycodes.contains(&(HidKeyCode::Tab as u8)), expected_tab);
            }
            crate::event::publish_event(KeyboardEvent::key(0, 0, false));
            let Report::KeyboardReport(released) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(released.modifier, ModifierCombination::LALT.into_bits());
            assert_eq!(released.keycodes, [0; 6]);
            let start = Instant::now();
            let report = if layer_change {
                keymap.activate_layer(1);
                embassy_time::with_timeout(Duration::from_millis(100), USB_REPORT_CHANNEL.receive())
                    .await
                    .expect("layer changes release the modifier before the 650 ms timeout")
            } else {
                USB_REPORT_CHANNEL.receive().await
            };
            let Report::KeyboardReport(report) = report.into_report() else {
                panic!("keyboard report");
            };
            assert_eq!(report.modifier, 0);
            assert_eq!(report.keycodes, [0; 6]);
            if !layer_change {
                assert!(start.elapsed() >= Duration::from_millis(600));
            }
        };
        embassy_futures::select::select(keyboard.run(), producer).await;
        assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
        assert!(keyboard.next_deadline().is_none());
    }

    #[cfg(all(
        feature = "ergohaven_window_switching",
        any(feature = "vial", feature = "ergohaven_rynk")
    ))]
    #[test]
    fn phenom_window_run_loop_wakes_at_deadline_without_input() {
        block_on(assert_window_loop_releases_modifier(false));
    }

    #[cfg(all(
        feature = "ergohaven_window_switching",
        any(feature = "vial", feature = "ergohaven_rynk")
    ))]
    #[test]
    fn phenom_window_run_loop_cancels_on_external_layer_change() {
        block_on(assert_window_loop_releases_modifier(true));
    }

    #[cfg(all(
        feature = "ergohaven_window_switching",
        any(feature = "vial", feature = "ergohaven_rynk")
    ))]
    #[test]
    fn phenom_window_expired_modifier_cannot_leak_into_queued_keys() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            let mut keyboard = create_test_keyboard();
            set_key_action(
                &mut keyboard,
                0,
                1,
                KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            );
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, true))
                .await;
            keyboard
                .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, false))
                .await;
            USB_REPORT_CHANNEL.clear();
            Timer::at(keyboard.next_deadline().unwrap()).await;
            crate::event::publish_event(KeyboardEvent::key(0, 1, true));
            crate::event::publish_event(KeyboardEvent::key(0, 1, false));
            let producer = async {
                for expected_key in [0, HidKeyCode::A as u8, 0] {
                    let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                        panic!("keyboard report");
                    };
                    assert_eq!(
                        report.modifier, 0,
                        "an expired window modifier must clear before queued ordinary input"
                    );
                    assert_eq!(report.keycodes[0], expected_key);
                }
            };
            embassy_futures::select::select(keyboard.run(), producer).await;
            assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
        });
    }

    #[cfg(feature = "ergohaven_window_switching")]
    #[test]
    fn phenom_window_switch_holds_platform_modifier_and_extends_650ms_deadline() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{Platform, USER_TOGGLE_MACOS};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            for platform in [Platform::Pc, Platform::Mac] {
                if keyboard.universal_symbols.platform() != platform {
                    keyboard.universal_symbols.handle(USER_TOGGLE_MACOS, None);
                }
                let modifier = if platform == Platform::Pc {
                    ModifierCombination::LALT
                } else {
                    ModifierCombination::LGUI
                };
                USB_REPORT_CHANNEL.clear();
                keyboard
                    .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, true))
                    .await;
                assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Tab);
                assert_eq!(keyboard.resolve_modifiers(true), modifier);
                keyboard
                    .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, false))
                    .await;
                assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
                assert_eq!(keyboard.resolve_modifiers(false), modifier);
                let original_deadline = keyboard.next_deadline().expect("window switch arms a deadline");
                Timer::after_millis(400).await;
                USB_REPORT_CHANNEL.clear();
                keyboard
                    .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, true))
                    .await;
                keyboard
                    .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, false))
                    .await;
                let extended = keyboard.next_deadline().unwrap();
                assert!(extended > original_deadline);
                Timer::at(original_deadline + Duration::from_millis(1)).await;
                keyboard.fire_expired().await;
                assert_eq!(keyboard.resolve_modifiers(false), modifier);
                USB_REPORT_CHANNEL.clear();
                Timer::at(extended).await;
                keyboard.fire_expired().await;
                assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
                assert!(keyboard.next_deadline().is_none());
                let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                    panic!("keyboard report");
                };
                assert_eq!(report.modifier, 0);
            }
        });
    }

    #[cfg(feature = "ergohaven_window_switching")]
    #[test]
    fn phenom_window_reverse_keeps_shift_until_release_and_preserves_physical_alt() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            keyboard
                .process_action_key(
                    HidKeyCode::LAlt,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 2, true),
                )
                .await;
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_key_action_normal(Action::User(55), KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Tab);
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::LALT | ModifierCombination::LSHIFT
            );
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 1, true),
                )
                .await;
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::LALT | ModifierCombination::LSHIFT
            );
            keyboard
                .process_action_key(
                    HidKeyCode::A,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 1, false),
                )
                .await;
            keyboard
                .process_key_action_normal(Action::User(55), KeyboardEvent::key(0, 0, false))
                .await;
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::LALT);
            USB_REPORT_CHANNEL.clear();
            Timer::at(keyboard.next_deadline().unwrap()).await;
            keyboard.fire_expired().await;
            assert_eq!(
                keyboard.resolve_modifiers(false),
                ModifierCombination::LALT,
                "timeout releases only its own modifier"
            );
            USB_REPORT_CHANNEL.clear();
            keyboard
                .process_action_key(
                    HidKeyCode::LAlt,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 2, false),
                )
                .await;
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
        });
    }

    #[cfg(all(
        feature = "ergohaven_window_switching",
        any(feature = "vial", feature = "ergohaven_rynk")
    ))]
    #[test]
    fn phenom_window_survives_layer_change_from_the_same_tap_hold_resolution() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            let mut config = BehaviorConfig::default();
            config
                .morse
                .profiles
                .push(MorseProfile::new(
                    Some(false),
                    Some(MorseMode::HoldOnOtherPress),
                    Some(2000),
                    Some(2000),
                ))
                .unwrap();
            let mut keyboard = create_test_keyboard_with_config(config);
            set_key_action(&mut keyboard, 0, 0, crate::ltp!(1, Space, 0));
            for layer in 0..2 {
                keyboard.keymap.set_action_at(
                    KeyboardEventSource::key_pos(1, 0),
                    layer,
                    KeyAction::Single(Action::User(54)),
                );
            }
            let keymap = keyboard.keymap;
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            USB_REPORT_CHANNEL.clear();
            let producer = async {
                publish_event(KeyboardEvent::key(0, 0, true));
                Timer::after_millis(1).await;
                publish_event(KeyboardEvent::key(0, 1, true));
                for expected_tab in [false, true] {
                    let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                        panic!("keyboard report");
                    };
                    assert_eq!(report.modifier, ModifierCombination::LALT.into_bits());
                    assert_eq!(report.keycodes.contains(&(HidKeyCode::Tab as u8)), expected_tab);
                }
                assert_eq!(keymap.get_activated_layer(), 1);
                publish_event(KeyboardEvent::key(0, 1, false));
                let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                    panic!("keyboard report");
                };
                assert_eq!(report.modifier, ModifierCombination::LALT.into_bits());
                assert_eq!(report.keycodes, [0; 6]);
                assert!(
                    embassy_time::with_timeout(Duration::from_millis(30), USB_REPORT_CHANNEL.receive())
                        .await
                        .is_err(),
                    "the layer change preceding WNEXT must not cancel the new session"
                );
            };
            embassy_futures::select::select(keyboard.run(), producer).await;
            assert!(keyboard.window_switch.is_some());
        });
    }

    #[cfg(feature = "ergohaven_window_switching")]
    #[test]
    fn phenom_window_cancellation_releases_only_window_owned_tab_and_shift() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            for id in [54, 55] {
                for physical_tab in [false, true] {
                    USB_REPORT_CHANNEL.clear();
                    if physical_tab {
                        keyboard
                            .process_action_key(
                                HidKeyCode::Tab,
                                ModifierCombination::new(),
                                KeyboardEvent::key(0, 1, true),
                            )
                            .await;
                        keyboard
                            .process_action_key(
                                HidKeyCode::LShift,
                                ModifierCombination::new(),
                                KeyboardEvent::key(0, 2, true),
                            )
                            .await;
                    }
                    keyboard
                        .process_key_action_normal(Action::User(id), KeyboardEvent::key(0, 0, true))
                        .await;
                    USB_REPORT_CHANNEL.clear();
                    if physical_tab {
                        keyboard.cancel_window_switch().await;
                    } else {
                        Timer::at(keyboard.next_deadline().unwrap()).await;
                        keyboard.fire_expired().await;
                    }
                    let held = keyboard.held_keycodes();
                    assert_eq!(
                        held.iter().filter(|&&key| key == HidKeyCode::Tab).count(),
                        usize::from(physical_tab)
                    );
                    assert_eq!(
                        keyboard.resolve_modifiers(false),
                        if physical_tab {
                            ModifierCombination::LSHIFT
                        } else {
                            ModifierCombination::new()
                        }
                    );
                    let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                        panic!("keyboard report");
                    };
                    assert_eq!(report.keycodes.contains(&(HidKeyCode::Tab as u8)), physical_tab);
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_key_action_normal(Action::User(id), KeyboardEvent::key(0, 0, false))
                        .await;
                    if physical_tab {
                        keyboard
                            .process_action_key(
                                HidKeyCode::Tab,
                                ModifierCombination::new(),
                                KeyboardEvent::key(0, 1, false),
                            )
                            .await;
                        keyboard
                            .process_action_key(
                                HidKeyCode::LShift,
                                ModifierCombination::new(),
                                KeyboardEvent::key(0, 2, false),
                            )
                            .await;
                    }
                }
            }
        });
    }

    #[cfg(feature = "ergohaven_window_switching")]
    #[test]
    fn phenom_window_commits_before_universal_symbols_without_reasserting_modifiers() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{
                Platform, USER_RUSSIAN_LETTER_START, USER_SET_ENGLISH, USER_SET_RUSSIAN, USER_SYMBOL_START,
                USER_TOGGLE_MACOS,
            };
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            for platform in [Platform::Pc, Platform::Mac] {
                keyboard.universal_symbols.handle(USER_SET_ENGLISH, None);
                if keyboard.universal_symbols.platform() != platform {
                    keyboard.universal_symbols.handle(USER_TOGGLE_MACOS, None);
                }
                let modifier = if platform == Platform::Pc {
                    ModifierCombination::LALT
                } else {
                    ModifierCombination::LGUI
                };
                for id in [USER_SYMBOL_START, USER_SET_RUSSIAN, USER_RUSSIAN_LETTER_START] {
                    USB_REPORT_CHANNEL.clear();
                    keyboard
                        .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, true))
                        .await;
                    keyboard
                        .process_key_action_normal(Action::User(54), KeyboardEvent::key(0, 0, false))
                        .await;
                    USB_REPORT_CHANNEL.clear();
                    let mut reports = std::vec::Vec::new();
                    let capture = async {
                        loop {
                            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report()
                            else {
                                panic!("keyboard report");
                            };
                            reports.push(report);
                        }
                    };
                    embassy_futures::select::select(
                        keyboard.process_universal_symbols_user_action(id, KeyboardEvent::key(0, 1, true)),
                        capture,
                    )
                    .await;
                    while let Ok(report) = USB_REPORT_CHANNEL.try_receive() {
                        let Report::KeyboardReport(report) = report.into_report() else {
                            panic!("keyboard report");
                        };
                        reports.push(report);
                    }
                    assert!(
                        keyboard.window_switch.is_none(),
                        "symbol or language action commits the window switch"
                    );
                    assert!(!reports.is_empty());
                    assert!(
                        reports.iter().all(|report| report.modifier & modifier.into_bits() == 0),
                        "window modifier cannot reappear in symbol reports"
                    );
                }
            }
        });
    }

    #[cfg(all(
        any(feature = "vial", feature = "ergohaven_rynk"),
        feature = "universal_symbols",
        feature = "storage"
    ))]
    #[test]
    fn universal_platform_saves_only_on_pressed_toggle_and_ordinary_grave_stays_ordinary() {
        block_on(async {
            let flash_channel = crate::storage::universal_test_flash_channel();
            use crate::universal_symbols::{Platform, USER_TOGGLE_MACOS};
            flash_channel.clear();
            let mut keyboard = create_test_keyboard();
            keyboard
                .process_universal_symbols_user_action(USER_TOGGLE_MACOS, KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keyboard.universal_symbols.platform(), Platform::Mac);
            let saved = flash_channel
                .try_receive()
                .expect("platform change must be queued for flash");
            assert_eq!(
                std::format!("{saved:?}"),
                "(Store(UniversalSymbolsPlatform(true)), None)"
            );
            keyboard
                .process_universal_symbols_user_action(USER_TOGGLE_MACOS, KeyboardEvent::key(0, 0, false))
                .await;
            assert!(flash_channel.try_receive().is_err(), "release must not write");
            keyboard
                .process_universal_symbols_user_action(0, KeyboardEvent::key(0, 0, true))
                .await;
            assert!(
                flash_channel.try_receive().is_err(),
                "unrelated user key must not write"
            );
            keyboard
                .process_universal_symbols_user_action(USER_TOGGLE_MACOS, KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keyboard.universal_symbols.platform(), Platform::Pc);
            assert_eq!(
                std::format!("{:?}", flash_channel.try_receive().unwrap()),
                "(Store(UniversalSymbolsPlatform(false)), None)"
            );
            crate::universal_symbols::set_layout_options(crate::universal_symbols::tests::ISO_LAYOUT_OPTION_MASK);
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Grave);
            assert!(flash_channel.try_receive().is_err());
        });
    }

    #[cfg(all(
        any(feature = "vial", feature = "ergohaven_rynk"),
        feature = "universal_symbols_iso",
        feature = "storage"
    ))]
    #[test]
    fn universal_mac_iso_reports_grave_tilde_and_ru_star_without_symbol_flash_writes() {
        block_on(async {
            use rmk_types::connection::UsbState;

            use crate::channel::USB_REPORT_CHANNEL;
            let flash_channel = crate::storage::universal_test_flash_channel();
            use crate::universal_symbols::{USER_SET_RUSSIAN, USER_SYMBOL_START, USER_TOGGLE_MACOS};
            flash_channel.clear();
            USB_REPORT_CHANNEL.clear();
            crate::state::set_usb_state(UsbState::Configured);
            crate::universal_symbols::set_layout_options(crate::universal_symbols::tests::ISO_LAYOUT_OPTION_MASK);
            let mut keyboard = create_test_keyboard();
            keyboard
                .process_universal_symbols_user_action(USER_TOGGLE_MACOS, KeyboardEvent::key(0, 0, true))
                .await;
            flash_channel.try_receive().expect("one platform write");
            for (id, expected_key, shift) in [(USER_SYMBOL_START + 7, 0x64, 0), (USER_SYMBOL_START + 8, 0x64, 2)] {
                keyboard
                    .process_universal_symbols_user_action(id, KeyboardEvent::key(0, 0, true))
                    .await;
                let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap().into_report() else {
                    panic!()
                };
                assert_eq!((report.keycodes[0], report.modifier), (expected_key, shift));
                while USB_REPORT_CHANNEL.try_receive().is_ok() {}
                assert!(flash_channel.try_receive().is_err(), "symbols must not write flash");
            }
            // Use existing language state transition, discard its switch reports.
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let consume = async {
                let mut sequence = std::vec::Vec::new();
                for _ in 0..13 {
                    let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                        panic!()
                    };
                    sequence.push((report.modifier, report.keycodes[0]));
                }
                sequence
            };
            let (handled, sequence) = embassy_futures::join::join(
                async {
                    let handled = keyboard
                        .process_universal_symbols_user_action(USER_SYMBOL_START + 21, KeyboardEvent::key(0, 0, true))
                        .await;
                    #[cfg(feature = "ergohaven_delayed_english")]
                    {
                        assert_eq!(
                            keyboard.universal_symbols.layout(),
                            crate::universal_symbols::HostLayout::English
                        );
                        Timer::after_millis(500).await;
                        keyboard.fire_expired().await;
                        assert!(keyboard.english_fallback.is_none());
                    }
                    handled
                },
                consume,
            )
            .await;
            assert!(handled);
            // Ctrl lead, chord, Ctrl-first release, Space release, restore;
            // Shift+8 tap; then the same complete layout switch back.
            assert_eq!(
                sequence,
                std::vec![
                    (1, 0),
                    (1, 44),
                    (0, 44),
                    (0, 0),
                    (0, 0),
                    (2, 37),
                    (0, 0),
                    (0, 0),
                    (1, 0),
                    (1, 44),
                    (0, 44),
                    (0, 0),
                    (0, 0)
                ]
            );
            assert!(flash_channel.try_receive().is_err());
        });
    }

    #[cfg(all(feature = "universal_symbols", feature = "storage", not(feature = "_no_usb")))]
    #[test]
    fn universal_layout_switch_report_order_and_mac_pc_50ms_settle() {
        block_on(async {
            use rmk_types::connection::UsbState;

            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::Platform;
            crate::state::set_usb_state(UsbState::Configured);
            let mut keyboard = create_test_keyboard();
            for platform in [Platform::Mac, Platform::Pc] {
                let mac_sequence = cfg!(any(feature = "vial", feature = "ergohaven_rynk")) && platform == Platform::Mac;
                USB_REPORT_CHANNEL.clear();
                let capture = async {
                    let mut reports = std::vec::Vec::new();
                    for _ in 0..if mac_sequence { 5 } else { 4 } {
                        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                            panic!()
                        };
                        reports.push((Instant::now(), report));
                    }
                    reports
                };
                let (_, reports) =
                    embassy_futures::join::join(keyboard.send_universal_symbols_layout_switch(platform), capture).await;
                let sequence: std::vec::Vec<_> = reports
                    .iter()
                    .map(|(_, report)| (report.modifier, report.keycodes))
                    .collect();
                let space = [HidKeyCode::Space as u8, 0, 0, 0, 0, 0];
                let released = [0; 6];
                let expected = if mac_sequence {
                    std::vec![(1, released), (1, space), (0, space), (0, released), (0, released)]
                } else {
                    let modifier = if platform == Platform::Mac { 1 } else { 8 };
                    std::vec![(modifier, space), (modifier, released), (0, released), (0, released)]
                };
                assert_eq!(sequence, expected);
                // Mac: modifier lead, chord hold, Ctrl-first release gap, settle.
                // PC retains its chord hold, immediate modifier release, settle.
                let intervals: &[u64] = if mac_sequence { &[20, 20, 10, 50] } else { &[10, 0, 50] };
                for (pair, minimum_ms) in reports.windows(2).zip(intervals) {
                    let elapsed = pair[1].0.duration_since(pair[0].0);
                    assert!(
                        elapsed >= Duration::from_millis(*minimum_ms),
                        "{platform:?}: {elapsed:?}"
                    );
                    assert!(
                        elapsed < Duration::from_millis(*minimum_ms + 5),
                        "{platform:?}: {elapsed:?}"
                    );
                }
            }
        });
    }

    #[cfg(all(
        any(feature = "vial", feature = "ergohaven_rynk"),
        feature = "universal_symbols_iso",
        feature = "storage"
    ))]
    #[test]
    fn universal_russian_fallback_waits_50ms_before_each_symbol_and_after_return() {
        block_on(async {
            use rmk_types::connection::UsbState;

            use crate::channel::USB_REPORT_CHANNEL;
            let flash_channel = crate::storage::universal_test_flash_channel();
            use crate::universal_symbols::{USER_SYMBOL_START, USER_SYNC};
            crate::state::set_usb_state(UsbState::Configured);
            crate::universal_symbols::restore_platform(true);
            crate::universal_symbols::set_layout_options(crate::universal_symbols::tests::ISO_LAYOUT_OPTION_MASK);
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols.handle(USER_SYNC, None);
            flash_channel.clear();
            let initial_state = keyboard.universal_symbols;
            for (id, usage, modifiers) in [
                (USER_SYMBOL_START + 7, 0x64, 0),
                (USER_SYMBOL_START + 8, 0x64, 2),
                (USER_SYMBOL_START + 21, 37, 2),
                (USER_SYMBOL_START + 28, 36, 2),
                (USER_SYMBOL_START + 29, 49, 2),
            ] {
                USB_REPORT_CHANNEL.clear();
                let capture = async {
                    let mut reports = std::vec::Vec::new();
                    for _ in 0..13 {
                        let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.receive().await.into_report() else {
                            panic!()
                        };
                        reports.push((Instant::now(), report));
                    }
                    reports
                };
                let (handled, reports) = embassy_futures::join::join(
                    async {
                        let handled = keyboard
                            .process_universal_symbols_user_action(id, KeyboardEvent::key(0, 0, true))
                            .await;
                        #[cfg(feature = "ergohaven_delayed_english")]
                        {
                            Timer::after_millis(499).await;
                            keyboard.fire_expired().await;
                            assert_eq!(
                                keyboard.universal_symbols.layout(),
                                crate::universal_symbols::HostLayout::English
                            );
                            assert!(
                                keyboard.english_fallback.is_some(),
                                "return must not happen before 500 ms"
                            );
                            Timer::after_millis(1).await;
                            keyboard.fire_expired().await;
                            assert!(keyboard.english_fallback.is_none());
                        }
                        handled
                    },
                    capture,
                )
                .await;
                assert!(handled);
                assert_eq!(keyboard.universal_symbols, initial_state);
                let sequence: std::vec::Vec<_> = reports.iter().map(|(_, r)| (r.modifier, r.keycodes[0])).collect();
                assert_eq!(
                    sequence,
                    std::vec![
                        (1, 0),
                        (1, 44),
                        (0, 44),
                        (0, 0),
                        (0, 0),
                        (modifiers, usage),
                        (0, 0),
                        (0, 0),
                        (1, 0),
                        (1, 44),
                        (0, 44),
                        (0, 0),
                        (0, 0),
                    ]
                );
                assert!(
                    reports[5].0.duration_since(reports[3].0) >= Duration::from_millis(50),
                    "symbol sent before layout-switch settle"
                );
                assert!(
                    reports[12].0.duration_since(reports[11].0) >= Duration::from_millis(50),
                    "return completed before layout-switch settle"
                );
                #[cfg(feature = "ergohaven_delayed_english")]
                {
                    let delay = reports[8].0.duration_since(reports[7].0);
                    assert!(delay >= Duration::from_millis(500), "return switch must be delayed");
                    assert!(delay < Duration::from_millis(505), "return switch missed its deadline");
                }
                assert!(flash_channel.try_receive().is_err());
            }
        });
    }

    #[cfg(all(
        feature = "universal_symbols",
        any(feature = "vial", feature = "ergohaven_rynk"),
        not(feature = "_no_usb")
    ))]
    #[test]
    fn universal_punctuation_burst_switches_and_restores_before_russian_typing() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{HostLayout, State, USER_SET_RUSSIAN, USER_SYMBOL_START, USER_TOGGLE_MACOS};

            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_TOGGLE_MACOS, None);
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            crate::state::set_usb_state(crate::types::connection::UsbState::Configured);
            USB_REPORT_CHANNEL.clear();

            let mut observed = std::vec::Vec::new();
            let mut drain = || {
                while let Ok(report) = USB_REPORT_CHANNEL.try_receive() {
                    if let Report::KeyboardReport(report) = report.into_report() {
                        if report.modifier == ModifierCombination::LCTRL.into_bits()
                            && report.keycodes.contains(&(HidKeyCode::Space as u8))
                        {
                            observed.push("switch");
                        }
                        if report.keycodes.contains(&(HidKeyCode::Grave as u8)) {
                            observed.push("grave");
                        }
                        if report.keycodes.contains(&(HidKeyCode::F as u8)) {
                            observed.push("letter");
                        }
                    }
                }
            };

            let press = KeyboardEvent::key(0, 0, true);
            for _ in 0..3 {
                assert!(
                    keyboard
                        .process_universal_symbols_user_action(USER_SYMBOL_START + 7, press)
                        .await
                );
                drain();
                Timer::after_millis(100).await;
            }
            keyboard
                .process_action_key(HidKeyCode::F, ModifierCombination::new(), press)
                .await;
            drain();

            let expected: &[&str] = if cfg!(feature = "ergohaven_delayed_english") {
                &["switch", "grave", "grave", "grave", "switch", "letter"]
            } else {
                &[
                    "switch", "grave", "switch", "switch", "grave", "switch", "switch", "grave", "switch", "letter",
                ]
            };
            assert_eq!(observed, expected);
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
        });
    }

    #[cfg(feature = "ergohaven_delayed_english")]
    #[test]
    fn english_fallback_keeps_english_until_a_following_letter() {
        block_on(async {
            use crate::universal_symbols::{State, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let russian = keyboard.universal_symbols;
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(
                keyboard.universal_symbols,
                State::default(),
                "fallback must leave English active"
            );
            keyboard
                .process_action_key(
                    HidKeyCode::F1,
                    ModifierCombination::new(),
                    KeyboardEvent::key(0, 1, true),
                )
                .await;
            assert_eq!(
                keyboard.universal_symbols,
                State::default(),
                "function keys do not end fallback"
            );
            keyboard
                .process_action_key(
                    HidKeyCode::A,
                    ModifierCombination::LSHIFT,
                    KeyboardEvent::key(0, 2, true),
                )
                .await;
            assert_eq!(
                keyboard.universal_symbols, russian,
                "restore Russian before the following shifted letter"
            );
        });
    }

    #[cfg(all(feature = "ergohaven_delayed_english", not(feature = "_no_usb")))]
    #[test]
    fn english_fallback_restores_russian_before_russian_letter_actions() {
        block_on(async {
            use crate::universal_symbols::{
                HostLayout, State, USER_RUSSIAN_LETTER_START, USER_SET_RUSSIAN, USER_SYMBOL_START,
            };
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let press = KeyboardEvent::key(0, 0, true);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, press)
                .await;
            crate::state::set_usb_state(crate::types::connection::UsbState::Configured);
            crate::channel::USB_REPORT_CHANNEL.clear();
            assert!(
                keyboard
                    .process_universal_symbols_user_action(USER_RUSSIAN_LETTER_START, press)
                    .await
            );
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            assert!(keyboard.english_fallback.is_none());
            let mut saw_letter = false;
            let mut saw_switch = false;
            while let Ok(report) = crate::channel::USB_REPORT_CHANNEL.try_receive() {
                if let Report::KeyboardReport(report) = report.into_report() {
                    if report.keycodes.contains(&(HidKeyCode::Space as u8)) {
                        saw_switch = true;
                    }
                    if report.keycodes.contains(&(HidKeyCode::LeftBracket as u8)) {
                        assert!(saw_switch, "restore Russian before emitting the letter");
                        saw_letter = true;
                    }
                }
            }
            assert!(saw_letter, "the assigned Russian letter must not be dropped");
        });
    }

    #[cfg(all(feature = "ergohaven_delayed_english", not(feature = "_no_usb")))]
    #[test]
    fn english_fallback_defers_the_return_switch_for_500_millis() {
        block_on(async {
            use crate::universal_symbols::{State, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let russian = keyboard.universal_symbols;
            crate::state::set_usb_state(crate::types::connection::UsbState::Configured);
            crate::channel::USB_REPORT_CHANNEL.clear();
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, KeyboardEvent::key(0, 0, true))
                .await;
            let mut switches = 0;
            while let Ok(report) = crate::channel::USB_REPORT_CHANNEL.try_receive() {
                if let Report::KeyboardReport(report) = report.into_report() {
                    if report.modifier == ModifierCombination::LGUI.into_bits()
                        && report.keycodes.contains(&(HidKeyCode::Space as u8))
                    {
                        switches += 1;
                    }
                }
            }
            assert_eq!(switches, 1, "the return switch must be deferred");
            Timer::after_millis(499).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols, State::default());
            Timer::after_millis(1).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols, russian);
        });
    }

    #[cfg(feature = "ergohaven_delayed_english")]
    #[test]
    fn english_fallback_extends_only_for_english_punctuation_and_honors_explicit_english() {
        block_on(async {
            use crate::universal_symbols::{HostLayout, State, USER_SET_ENGLISH, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            let press = KeyboardEvent::key(0, 0, true);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, press)
                .await;
            Timer::after_millis(450).await;
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 16, press)
                .await;
            Timer::after_millis(100).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            keyboard
                .process_universal_symbols_user_action(USER_SET_ENGLISH, press)
                .await;
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            assert!(keyboard.english_fallback.is_none());
        });
    }

    #[cfg(feature = "ergohaven_delayed_english")]
    #[test]
    fn english_fallback_timeout_is_not_starved_by_queued_function_keys() {
        block_on(async {
            use crate::universal_symbols::{HostLayout, State, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, KeyboardEvent::key(0, 0, true))
                .await;
            Timer::after_millis(501).await;
            keyboard
                .process_inner(KeyboardEvent {
                    source: KeyboardEventSource::KeyCode(HidKeyCode::F1),
                    pressed: true,
                })
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            assert!(keyboard.english_fallback.is_none());
        });
    }

    #[cfg(feature = "ergohaven_delayed_english")]
    #[test]
    fn english_fallback_retries_a_full_report_and_keeps_numero_symmetric() {
        block_on(async {
            use crate::universal_symbols::{HostLayout, State, USER_NUMERO, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard
                .process_universal_symbols_user_action(USER_NUMERO, KeyboardEvent::key(0, 0, true))
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            assert!(keyboard.english_fallback.is_none());
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, KeyboardEvent::key(0, 0, true))
                .await;
            let held = [
                HidKeyCode::A,
                HidKeyCode::B,
                HidKeyCode::C,
                HidKeyCode::D,
                HidKeyCode::E,
                HidKeyCode::F,
            ];
            for (index, key) in held.into_iter().enumerate() {
                keyboard.register_key(
                    key,
                    ModifierCombination::new(),
                    KeyboardEvent::key(1, index as u8, true),
                );
            }
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            assert!(keyboard.english_fallback.is_some());
            keyboard.unregister_key(
                HidKeyCode::F,
                ModifierCombination::new(),
                KeyboardEvent::key(1, 5, false),
            );
            Timer::after_millis(10).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            assert!(keyboard.english_fallback.is_none());
        });
    }

    #[cfg(all(feature = "ergohaven_delayed_english", not(feature = "_no_usb")))]
    #[test]
    fn english_fallback_timeout_preserves_held_modifiers() {
        block_on(async {
            use crate::universal_symbols::{State, USER_SET_RUSSIAN, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, KeyboardEvent::key(0, 0, true))
                .await;
            keyboard.register_key(
                HidKeyCode::No,
                ModifierCombination::LSHIFT,
                KeyboardEvent::key(0, 1, true),
            );
            crate::state::set_usb_state(crate::types::connection::UsbState::Configured);
            crate::channel::USB_REPORT_CHANNEL.clear();
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            let mut last_report = None;
            while let Ok(report) = crate::channel::USB_REPORT_CHANNEL.try_receive() {
                if let Report::KeyboardReport(report) = report.into_report() {
                    last_report = Some(report);
                }
            }
            let report = last_report.expect("restore emits a final held-key report");
            assert_eq!(report.modifier, ModifierCombination::LSHIFT.into_bits());
            assert_eq!(report.keycodes, [0; 6]);
            assert!(keyboard.english_fallback.is_none());
        });
    }

    #[cfg(feature = "ergohaven_delayed_english")]
    #[test]
    fn english_fallback_consumes_host_observations_and_toggle_cancels_the_timer() {
        block_on(async {
            use crate::universal_symbols::{HostLayout, State, USER_SYMBOL_START, USER_TOGGLE};
            let mut keyboard = create_test_keyboard();
            keyboard.universal_symbols = State::default();
            crate::host_data::update_layout(1);
            let press = KeyboardEvent::key(0, 0, true);
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, press)
                .await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            // The host finally announces the English switch during the fallback window.
            crate::host_data::update_layout(0);
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START, press)
                .await;
            assert_eq!(
                keyboard.universal_symbols.layout(),
                HostLayout::Russian,
                "a consumed English notice must not undo the return"
            );
            keyboard
                .process_universal_symbols_user_action(USER_SYMBOL_START + 15, press)
                .await;
            keyboard.process_universal_symbols_user_action(USER_TOGGLE, press).await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
            assert!(keyboard.english_fallback.is_none());
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
        });
    }

    #[cfg(all(feature = "ergohaven_delayed_english", feature = "ergohaven_language_helpers"))]
    #[test]
    fn english_fallback_hands_off_to_ruen_word() {
        block_on(async {
            use crate::universal_symbols::{HostLayout, USER_SYMBOL_START};
            let mut keyboard = create_test_keyboard();
            let press = KeyboardEvent::key(0, 0, true);
            crate::host_data::update_layout(1);
            assert!(
                keyboard
                    .process_universal_symbols_user_action(USER_SYMBOL_START + 15, press)
                    .await
            );
            assert!(keyboard.english_fallback.is_some());
            crate::host_data::update_layout(0);

            assert_eq!(keyboard.process_ruen_user_action(56, press).await, Some(true));
            assert!(keyboard.english_fallback.is_none());
            Timer::after_millis(501).await;
            keyboard.fire_expired().await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::English);
            keyboard.finish_ruen_word(HidKeyCode::Space, true).await;
            assert_eq!(keyboard.universal_symbols.layout(), HostLayout::Russian);
        });
    }

    /// A test keyboard with one touchpad, whose actions per layer come from `touch_map`.
    fn create_test_keyboard_with_touch(touch_map: [[TouchAction; 1]; 2]) -> Keyboard<'static> {
        let mut config = BehaviorConfig::default();
        // `get_keymap`'s tap-hold at (row 2, col 1) references profile index 0.
        let _ = config.morse.profiles.push(MorseProfile::new(
            Some(true),
            Some(MorseMode::PermissiveHold),
            None,
            None,
        ));
        let behavior_config: &'static mut BehaviorConfig = Box::leak(Box::new(config));
        let per_key_config: &'static PositionalConfig<5, 14> = Box::leak(Box::new(PositionalConfig::default()));
        let data = Box::leak(Box::new(
            crate::keymap::KeymapData::new(get_keymap()).with_touch(touch_map),
        ));
        let keymap = Box::leak(Box::new(block_on(KeyMap::new(data, behavior_config, per_key_config))));
        Keyboard::new(keymap)
    }

    /// A press or release of touchpad 0's tap.
    fn tap(pressed: bool) -> KeyboardEvent {
        KeyboardEvent {
            pressed,
            source: KeyboardEventSource::Touch(TouchPos {
                id: 0,
                gesture: TouchGesture::Tap,
            }),
        }
    }

    #[test]
    fn touch_gesture_runs_its_action_on_the_active_layer() {
        let main = async {
            let mut keyboard = create_test_keyboard_with_touch([
                [TouchAction::new().with(TouchGesture::Tap, k!(B))],
                [TouchAction::new().with(TouchGesture::Tap, k!(C))],
            ]);

            keyboard.process_inner(tap(true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::B);
            keyboard.process_inner(tap(false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // A tap started on layer 0 releases its layer 0 action after layer 1 turns on.
            keyboard.process_inner(tap(true)).await;
            keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
            keyboard.process_inner(tap(false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // With layer 1 on, the tap runs layer 1's action.
            keyboard.process_inner(tap(true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::C);
            keyboard.process_inner(tap(false)).await;
            keyboard.process_inner(KeyboardEvent::key(4, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };
        block_on(main);
    }

    #[test]
    fn a_transparent_touch_gesture_takes_the_action_below() {
        let main = async {
            let mut keyboard = create_test_keyboard_with_touch([
                [TouchAction::new().with(TouchGesture::Tap, k!(B))],
                [TouchAction::transparent()],
            ]);

            keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
            keyboard.process_inner(tap(true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::B);
            keyboard.process_inner(tap(false)).await;
            keyboard.process_inner(KeyboardEvent::key(4, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };
        block_on(main);
    }

    #[test]
    fn direct_keycodes_bypass_keymap_combos_and_forks() {
        block_on(async {
            let mut behavior = BehaviorConfig::default();
            behavior.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
                [k!(Right), k!(Up)],
                k!(Escape),
                None,
            )));
            behavior
                .fork
                .forks
                .push(Fork {
                    trigger: k!(Right),
                    positive_output: k!(B),
                    negative_output: k!(C),
                    ..Fork::default()
                })
                .unwrap();
            let mut keyboard = create_test_keyboard_with_config(behavior);
            keyboard.keymap.activate_layer(1);
            keyboard
                .process_inner(KeyboardEvent::virtual_key(HidKeyCode::Right as u8, true))
                .await;
            keyboard
                .process_inner(KeyboardEvent::virtual_key(HidKeyCode::Right as u8, false))
                .await;
            assert!(keyboard.registered.is_empty());
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, true))
                .await;
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Up, true))
                .await;
            assert_eq!(&keyboard.held_keycodes()[..2], &[HidKeyCode::Right, HidKeyCode::Up]);
            assert!(keyboard.held_buffer.is_empty());
            assert!(keyboard.fork_states.iter().all(Option::is_none));
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, false))
                .await;
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Up, false))
                .await;
            assert!(keyboard.registered.is_empty());
        });
    }

    #[test]
    fn repeated_direct_presses_do_not_release_physical_keys() {
        block_on(async {
            let mut keyboard = create_test_keyboard();
            for keycode in [HidKeyCode::Right, HidKeyCode::LShift] {
                keyboard.keymap.set_action_at(
                    KeyboardEventSource::key_pos(0, 0),
                    0,
                    KeyAction::Single(Action::Key(KeyCode::Hid(keycode))),
                );
                keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
                keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
                keyboard.process_inner(KeyboardEvent::keycode(keycode, true)).await;
                keyboard.process_inner(KeyboardEvent::keycode(keycode, true)).await;
                assert_eq!(keyboard.registered.len(), 2);
                keyboard.process_inner(KeyboardEvent::keycode(keycode, false)).await;
                assert_eq!(keyboard.registered.len(), 1);
                assert_eq!(keyboard.registered[0].source, KeyboardEventSource::key_pos(0, 0));
                keyboard.process_inner(KeyboardEvent::keycode(keycode, false)).await;
                assert_eq!(keyboard.registered.len(), 1);
                keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
                assert!(keyboard.registered.is_empty());
            }
        });
    }

    #[cfg(not(feature = "_no_usb"))]
    #[test]
    fn direct_keycodes_use_normal_oneshot_and_consumer_execution() {
        use rmk_types::connection::UsbState;
        use rmk_types::keycode::ConsumerKey;

        use crate::channel::USB_REPORT_CHANNEL;

        block_on(async {
            let mut keyboard = create_test_keyboard();
            crate::state::set_usb_state(UsbState::Configured);
            USB_REPORT_CHANNEL.clear();
            keyboard.osm_state = OneShotState::Single(ModifierCombination::new().with_left_shift(true));
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, true))
                .await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap().into_report() else {
                panic!()
            };
            assert_eq!(report.modifier, 2);
            assert_eq!(report.keycodes[0], HidKeyCode::Right as u8);
            assert!(matches!(keyboard.osm_state, OneShotState::None));
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::Right, false))
                .await;
            let Report::KeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap().into_report() else {
                panic!()
            };
            assert_eq!(report.modifier, 0);
            assert_eq!(report.keycodes, [0; 6]);

            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::AudioVolUp, true))
                .await;
            let Report::MediaKeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap().into_report() else {
                panic!()
            };
            assert_eq!({ report.usage_id }, u16::from(ConsumerKey::VolumeIncrement));
            keyboard
                .process_inner(KeyboardEvent::keycode(HidKeyCode::AudioVolUp, false))
                .await;
            let Report::MediaKeyboardReport(report) = USB_REPORT_CHANNEL.try_receive().unwrap().into_report() else {
                panic!()
            };
            assert_eq!({ report.usage_id }, 0);
        });
    }

    #[test]
    fn unbound_key_preserves_action_event_delivery_after_merge() {
        // Generic host fixtures have no ActionEvent subscribers. CI also runs
        // this test against the real K:04 profile, which allocates one.
        if crate::ACTION_EVENT_SUB_SIZE == 0 {
            return;
        }
        block_on(async {
            use crate::event::EventSubscriber;
            let mut subscriber = ActionEvent::subscriber();
            let mut keyboard = create_test_keyboard();
            for pressed in [true, false] {
                let event = KeyboardEvent::key(0, 0, pressed);
                keyboard
                    .process_key_action_inner(&KeyAction::No, event, Instant::now())
                    .await;
                let delivered = subscriber.next_event().await;
                assert_eq!(delivered.action, Action::No);
                assert_eq!(delivered.keyboard_event, event);
            }
        });
    }

    #[test]
    fn test_register_key() {
        let main = async {
            let mut keyboard = create_test_keyboard();
            keyboard.register_key(
                HidKeyCode::A,
                ModifierCombination::new(),
                KeyboardEvent::key(2, 1, true),
            );
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);
        };
        block_on(main);
    }

    #[cfg(all(
        any(feature = "vial", feature = "ergohaven_rynk"),
        feature = "universal_symbols",
        not(feature = "_no_usb")
    ))]
    #[test]
    fn universal_extended_russian_letters_preserve_shift_and_caps_word_in_reports() {
        block_on(async {
            use crate::channel::USB_REPORT_CHANNEL;
            use crate::universal_symbols::{USER_SET_RUSSIAN, USER_TOGGLE_MACOS};
            crate::state::set_usb_state(rmk_types::connection::UsbState::Configured);
            for mac in [false, true] {
                for shifted in [false, true] {
                    for caps in [false, true] {
                        let mut keyboard = create_test_keyboard();
                        keyboard.universal_symbols.handle(USER_SET_RUSSIAN, None);
                        if mac {
                            keyboard.universal_symbols.handle(USER_TOGGLE_MACOS, None);
                        }
                        if shifted {
                            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
                        }
                        if caps {
                            keyboard.caps_word.toggle();
                        }
                        for (id, key) in [
                            (0xB5, HidKeyCode::Semicolon),
                            (0xB6, HidKeyCode::Quote),
                            (0xB7, if mac { HidKeyCode::Backslash } else { HidKeyCode::Grave }),
                        ] {
                            USB_REPORT_CHANNEL.clear();
                            keyboard
                                .process_universal_symbols_user_action(id, KeyboardEvent::key(0, 0, true))
                                .await;
                            let Report::KeyboardReport(report) =
                                USB_REPORT_CHANNEL.try_receive().unwrap().into_report()
                            else {
                                panic!()
                            };
                            assert_eq!(report.keycodes[0], key as u8);
                            assert_eq!(report.modifier & 2 != 0, shifted || caps);
                            assert_eq!(keyboard.caps_word.is_active(), caps);
                        }
                        USB_REPORT_CHANNEL.clear();
                    }
                }
            }
        });
    }

    #[test]
    fn test_basic_key_press_release() {
        let main = async {
            let mut keyboard = create_test_keyboard();

            // Press A key
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Grave); // A key's HID code is 0x04

            // Release A key
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };
        block_on(main);
    }

    #[cfg(all(any(feature = "vial", feature = "ergohaven_rynk"), feature = "universal_symbols"))]
    #[test]
    fn universal_macros_execute_on_release_including_tap_hold() {
        block_on(async {
            use crate::universal_symbols::{State, USER_SET_ENGLISH, USER_SET_RUSSIAN, USER_TOGGLE};
            let mut keyboard = create_test_keyboard();
            let english = State::default();
            let mut russian = english;
            russian.handle(USER_SET_RUSSIAN, None);
            // RU, EN and TOGGLE on three keys. The Vial macro encoding has no keycode
            // for a `User` id above 63, so the layout switch is a direct key action,
            // not a macro. Actual switching uses the normal Universal report path,
            // including its mock-clock delays.
            set_key_action(&mut keyboard, 0, 0, KeyAction::Single(Action::User(USER_SET_RUSSIAN)));
            set_key_action(&mut keyboard, 0, 1, KeyAction::Single(Action::User(USER_SET_ENGLISH)));
            set_key_action(&mut keyboard, 0, 2, KeyAction::Single(Action::User(USER_TOGGLE)));
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.universal_symbols, russian);
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert_eq!(keyboard.universal_symbols, english);
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.universal_symbols, russian);
            // A native tap-hold with the switch on its hold branch: the switch fires
            // when the hold is selected, on the timeout, and the release adds nothing.
            set_key_action(
                &mut keyboard,
                1,
                0,
                KeyAction::TapHold(Action::No, Action::User(USER_TOGGLE), 0),
            );
            keyboard.process_inner(KeyboardEvent::key(1, 0, true)).await;
            assert_eq!(keyboard.universal_symbols, russian);
            force_timeout_first_hold(&mut keyboard).await;
            assert_eq!(keyboard.universal_symbols, english);
            keyboard.process_inner(KeyboardEvent::key(1, 0, false)).await;
            assert_eq!(keyboard.universal_symbols, english);
            keyboard.process_inner(KeyboardEvent::key(0, 2, true)).await;
            assert_eq!(keyboard.universal_symbols, russian);

            use rmk_types::morse::{Morse, MorseProfile};
            keyboard
                .keymap
                .with_morse_mut(0, |morse| {
                    *morse = Morse::new_from_vial(
                        Action::No,
                        Action::User(USER_TOGGLE),
                        Action::No,
                        Action::User(USER_TOGGLE),
                        MorseProfile::const_default(),
                    );
                })
                .expect("dynamic Morse slot");
            set_key_action(&mut keyboard, 1, 1, KeyAction::Morse(0));
            keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
            assert_eq!(keyboard.universal_symbols, russian);
            force_timeout_first_hold(&mut keyboard).await;
            assert_eq!(keyboard.universal_symbols, english);
            keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
            assert_eq!(keyboard.universal_symbols, english);
        });
    }

    #[test]
    #[cfg(all(any(feature = "vial", feature = "ergohaven_rynk"), feature = "universal_symbols"))]
    fn universal_macro_layout_switch_with_full_report_keeps_layout_state() {
        block_on(async {
            use crate::universal_symbols::{State, USER_SET_ENGLISH, USER_SET_RUSSIAN, USER_TOGGLE};
            for (starts_russian, command) in [
                (false, USER_SET_RUSSIAN),
                (true, USER_SET_ENGLISH),
                (false, USER_TOGGLE),
            ] {
                let mut keyboard = create_test_keyboard();
                let mut initial = State::default();
                if starts_russian {
                    initial.handle(USER_SET_RUSSIAN, None);
                }
                keyboard.universal_symbols = initial;
                let held = [
                    HidKeyCode::A,
                    HidKeyCode::B,
                    HidKeyCode::C,
                    HidKeyCode::D,
                    HidKeyCode::E,
                    HidKeyCode::F,
                ];
                for (index, key) in held.iter().enumerate() {
                    keyboard.register_key(
                        *key,
                        ModifierCombination::new(),
                        KeyboardEvent::key(index as u8 / 3, index as u8 % 3, true),
                    );
                }
                // The switch is a direct key action on a position clear of the held keys.
                set_key_action(&mut keyboard, 3, 3, KeyAction::Single(Action::User(command)));
                keyboard.process_inner(KeyboardEvent::key(3, 3, true)).await;
                keyboard.process_inner(KeyboardEvent::key(3, 3, false)).await;
                assert_eq!(keyboard.universal_symbols, initial, "command={command:#x}");
                assert_eq!(keyboard.held_keycodes(), held);

                keyboard.unregister_key(
                    HidKeyCode::F,
                    ModifierCombination::new(),
                    KeyboardEvent::key(1, 2, false),
                );
                keyboard.process_inner(KeyboardEvent::key(3, 3, true)).await;
                let mut switched = initial;
                switched.handle(command, None);
                assert_eq!(keyboard.universal_symbols, switched);
                assert_eq!(
                    keyboard.held_keycodes(),
                    [
                        HidKeyCode::A,
                        HidKeyCode::B,
                        HidKeyCode::C,
                        HidKeyCode::D,
                        HidKeyCode::E,
                        HidKeyCode::No
                    ]
                );
            }
        });
    }

    #[test]
    fn test_modifier_key() {
        let main = async {
            let mut keyboard = create_test_keyboard();

            // Press Shift key
            keyboard.register_key(
                HidKeyCode::LShift,
                ModifierCombination::new(),
                KeyboardEvent::key(3, 0, true),
            );
            assert_eq!(
                keyboard.held_modifiers(),
                ModifierCombination::new().with_left_shift(true)
            ); // Left Shift's modifier bit is 0x02

            // Release Shift key
            keyboard.unregister_key(
                HidKeyCode::LShift,
                ModifierCombination::new(),
                KeyboardEvent::key(3, 0, false),
            );
            assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
        };
        block_on(main);
    }

    #[test]
    fn test_multiple_keys() {
        let main = async {
            let mut keyboard = create_test_keyboard();

            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert!(keyboard.held_keycodes().contains(&HidKeyCode::Grave));

            keyboard.process_inner(KeyboardEvent::key(1, 0, true)).await;
            assert!(
                keyboard.held_keycodes().contains(&HidKeyCode::Grave)
                    && keyboard.held_keycodes().contains(&HidKeyCode::Tab)
            );

            keyboard.process_inner(KeyboardEvent::key(1, 0, false)).await;
            assert!(
                keyboard.held_keycodes().contains(&HidKeyCode::Grave)
                    && !keyboard.held_keycodes().contains(&HidKeyCode::Tab)
            );

            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert!(!keyboard.held_keycodes().contains(&HidKeyCode::Grave));
            assert!(keyboard.held_keycodes().iter().all(|&k| k == HidKeyCode::No));
        };

        block_on(main);
    }

    #[test]
    fn test_repeat_key_single() {
        let main = async {
            let mut keyboard = create_test_keyboard();
            keyboard.keymap.set_action_at(
                KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }),
                0,
                KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Again))),
            );

            // first press ever of the Again issues KeyCode:No
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No); // A key's HID code is 0x04

            // Press A key
            keyboard.process_inner(KeyboardEvent::key(2, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Escape); // A key's HID code is 0x04

            // Release A key
            keyboard.process_inner(KeyboardEvent::key(2, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // after another key is pressed, that key is repeated
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Escape); // A key's HID code is 0x04

            // releasing the repeat key
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No); // A key's HID code is 0x04

            // Press S key
            keyboard.process_inner(KeyboardEvent::key(1, 2, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::W); // A key's HID code is 0x04

            // after another key is pressed, that key is repeated
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::W); // A key's HID code is 0x04
        };
        block_on(main);
    }

    #[test]
    fn test_repeat_key_th() {
        let main = async {
            let mut keyboard = create_test_keyboard();
            keyboard.keymap.set_action_at(
                KeyboardEventSource::Key(KeyPos { row: 0, col: 0 }),
                0,
                KeyAction::TapHold(
                    Action::Key(KeyCode::Hid(HidKeyCode::F)),
                    Action::Key(KeyCode::Hid(HidKeyCode::Again)),
                    Default::default(),
                ),
            );
            keyboard.keymap.set_action_at(
                KeyboardEventSource::Key(KeyPos { row: 2, col: 1 }),
                0,
                KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            );
            keyboard.keymap.set_action_at(
                KeyboardEventSource::Key(KeyPos { row: 2, col: 2 }),
                0,
                KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::S))),
            );

            // Press down F
            // first press ever of the Again issues KeyCode:No
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            keyboard.send_keyboard_report_with_resolved_modifiers(true).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            // Release F
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

            // Press A key
            keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);

            // Release A key
            keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Release F
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;

            // Here release event should make again into hold

            // Skip ahead 200ms of virtual time.
            embassy_time::MockDriver::get().advance(Duration::from_millis(200));
            // after another key is pressed, that key is repeated
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            force_timeout_first_hold(&mut keyboard).await;

            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);

            // releasing the repeat key
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Press S key
            keyboard.process_inner(KeyboardEvent::key(2, 2, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);

            // after another key is pressed, that key is repeated
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);
        };
        block_on(main);
    }

    #[test]
    fn test_key_action_transparent() {
        let main = async {
            let mut keyboard = create_test_keyboard();

            // Activate layer 1
            keyboard.process_action_layer_switch(1, KeyboardEvent::key(0, 0, true));

            // Press Transparent key (Q on lower layer)
            keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Q); // Q key's HID code is 0x14

            // Release Transparent key
            keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };
        block_on(main);
    }

    #[test]
    fn test_key_action_no() {
        let main = async {
            let mut keyboard = create_test_keyboard();

            // Press No key
            keyboard.process_inner(KeyboardEvent::key(4, 3, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Release No key
            keyboard.process_inner(KeyboardEvent::key(4, 3, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };
        block_on(main);
    }

    #[test]
    fn magic_actions_are_press_triggered_and_resolve_key_modifiers() {
        let main = async {
            let mut keyboard = create_test_keyboard();
            let magic = Action::User(MagicAction::SwapLAltLGui.user_id());
            let magic_event = KeyboardEvent::key(0, 0, true);

            keyboard.process_key_action_normal(magic, magic_event).await;
            assert!(keyboard.keymap.magic_config().swap_lalt_lgui);

            // QMK magic actions ignore key-up. A held key must not toggle or
            // undo the setting when the source key is released.
            keyboard
                .process_key_action_normal(magic, KeyboardEvent::key(0, 0, false))
                .await;
            assert!(keyboard.keymap.magic_config().swap_lalt_lgui);

            keyboard.keymap.set_action_at(
                KeyboardEventSource::key_pos(0, 0),
                0,
                KeyAction::Single(Action::KeyWithModifier(HidKeyCode::A, ModifierCombination::LALT)),
            );
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::A);
            assert_eq!(keyboard.resolve_modifiers(true), ModifierCombination::LGUI);

            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
        };
        block_on(main);
    }

    #[test]
    fn magic_action_clears_registered_outputs_but_preserves_pending_state() {
        let main = async {
            let combo = Combo::new(rmk_types::combo::Combo::new([k!(A), k!(B)], k!(C), None));
            let mut behavior = BehaviorConfig::default();
            behavior.combo.combos[0] = Some(combo);
            let mut keyboard = create_test_keyboard_with_config(behavior);
            let magic_action = KeyAction::Single(Action::User(MagicAction::GuiOff.user_id()));

            // Both layers expose the magic key so this remains reachable while
            // the momentary layer is held.
            for layer in 0..2 {
                keyboard
                    .keymap
                    .set_action_at(KeyboardEventSource::key_pos(0, 0), layer, magic_action);
                keyboard
                    .keymap
                    .set_action_at(KeyboardEventSource::key_pos(1, 0), layer, k!(A));
                keyboard
                    .keymap
                    .set_action_at(KeyboardEventSource::key_pos(2, 0), layer, k!(B));
            }
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(1, 2), 1, thp!(A, LShift, 0));

            // Hold a momentary layer, a tap-hold key, and a combo.
            keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
            assert!(keyboard.keymap.is_layer_active(1));
            keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 2, true)).await;
            assert!(!keyboard.held_buffer.is_empty());

            // QMK's clear_keyboard clears registered HID outputs, but leaves
            // combo/tap-hold authoring state and the held momentary layer.
            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert!(keyboard.keymap.is_layer_active(1));
            assert!(!keyboard.held_buffer.is_empty());
            assert!(keyboard.registered.is_empty());
            assert!(keyboard.keymap.with_combos(|combos| {
                combos
                    .iter()
                    .flatten()
                    .any(|combo| combo.keys_pressed() != 0 || combo.is_triggered())
            }));

            // Releases belonging to the old layer/action still resolve cleanly
            // after the reset and cannot leave stale output behind.
            for event in [
                KeyboardEvent::key(0, 0, false),
                KeyboardEvent::key(4, 9, false),
                KeyboardEvent::key(2, 1, false),
                KeyboardEvent::key(0, 1, false),
                KeyboardEvent::key(0, 2, false),
            ] {
                keyboard.process_inner(event).await;
            }
            assert!(!keyboard.keymap.is_layer_active(1));
            assert!(keyboard.held_buffer.is_empty());
            assert!(keyboard.registered.is_empty());
        };
        block_on(main);
    }

    #[test]
    fn magic_action_preserves_a_toggled_layer() {
        block_on(async {
            let mut keyboard = create_test_keyboard();
            let toggle = KeyAction::Single(Action::LayerToggle(1));
            let magic = KeyAction::Single(Action::User(MagicAction::GuiOff.user_id()));
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 0), 0, toggle);
            for layer in 0..2 {
                keyboard
                    .keymap
                    .set_action_at(KeyboardEventSource::key_pos(1, 0), layer, magic);
            }

            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert!(keyboard.keymap.is_layer_active(1));
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert!(keyboard.keymap.is_layer_active(1));
            keyboard.process_inner(KeyboardEvent::key(0, 1, false)).await;
            assert!(keyboard.keymap.is_layer_active(1));
        });
    }

    #[test]
    fn magic_action_from_tap_hold_does_not_reinsert_stale_release_state() {
        block_on(async {
            let mut keyboard = create_test_keyboard();
            let magic = Action::User(MagicAction::GuiOff.user_id());
            keyboard.keymap.set_action_at(
                KeyboardEventSource::key_pos(0, 0),
                0,
                KeyAction::TapHold(Action::Key(KeyCode::Hid(HidKeyCode::A)), magic, 0),
            );

            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            force_timeout_first_hold(&mut keyboard).await;
            assert!(keyboard.keymap.magic_config().no_gui);
            assert!(!keyboard.held_buffer.is_empty());

            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert!(keyboard.held_buffer.is_empty());
            assert!(keyboard.registered.is_empty());
        });
    }

    #[test]
    fn magic_action_remains_available_as_a_combo_input() {
        block_on(async {
            let mut behavior = BehaviorConfig::default();
            behavior.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
                [KeyAction::Single(Action::User(MagicAction::GuiOff.user_id())), k!(A)],
                k!(B),
                None,
            )));
            let mut keyboard = create_test_keyboard_with_config(behavior);
            keyboard.keymap.set_action_at(
                KeyboardEventSource::key_pos(0, 0),
                0,
                KeyAction::Single(Action::User(MagicAction::GuiOff.user_id())),
            );
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(1, 0), 0, k!(A));

            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            assert!(!keyboard.keymap.magic_config().no_gui);
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert!(!keyboard.keymap.magic_config().no_gui);
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::B);

            keyboard.process_inner(KeyboardEvent::key(0, 1, false)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert_eq!(keyboard.held_keycodes(), [HidKeyCode::No; 6]);
        });
    }

    #[test]
    fn magic_clear_preserves_release_of_a_held_tap_hold_layer() {
        block_on(async {
            let mut keyboard = create_test_keyboard();
            let layer_hold = KeyAction::TapHold(k!(A).to_action(), Action::LayerOn(1), 0);
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 0), 0, layer_hold);
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 0), 1, layer_hold);
            keyboard.keymap.set_action_at(
                KeyboardEventSource::key_pos(1, 0),
                1,
                KeyAction::Single(Action::User(MagicAction::GuiOff.user_id())),
            );

            keyboard.process_inner(KeyboardEvent::key(0, 0, true)).await;
            force_timeout_first_hold(&mut keyboard).await;
            assert!(keyboard.keymap.is_layer_active(1));

            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert!(keyboard.keymap.magic_config().no_gui);
            assert!(keyboard.keymap.is_layer_active(1));
            assert!(!keyboard.held_buffer.is_empty());

            keyboard.process_inner(KeyboardEvent::key(0, 0, false)).await;
            assert!(!keyboard.keymap.is_layer_active(1));
            assert!(keyboard.held_buffer.is_empty());
        });
    }

    #[test]
    fn magic_clear_preserves_release_of_a_combo_layer_output() {
        block_on(async {
            let mut behavior = BehaviorConfig::default();
            behavior.combo.combos[0] = Some(Combo::new(rmk_types::combo::Combo::new(
                [k!(A), k!(B)],
                KeyAction::Single(Action::LayerOn(1)),
                None,
            )));
            let mut keyboard = create_test_keyboard_with_config(behavior);
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 0), 0, k!(A));
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 1), 0, k!(B));

            keyboard
                .process_key_action_normal(Action::LayerOn(1), KeyboardEvent::combo(0, true))
                .await;
            assert!(keyboard.keymap.is_layer_active(1));
            keyboard
                .process_key_action_normal(
                    Action::User(MagicAction::GuiOff.user_id()),
                    KeyboardEvent::key(0, 2, true),
                )
                .await;
            assert!(keyboard.keymap.is_layer_active(1));

            keyboard
                .process_key_action_normal(Action::LayerOn(1), KeyboardEvent::combo(0, false))
                .await;
            assert!(!keyboard.keymap.is_layer_active(1));
        });
    }

    #[test]
    fn magic_action_preserves_a_held_fork_without_stale_release() {
        block_on(async {
            let fork = Fork {
                trigger: k!(Dot),
                negative_output: k!(Dot),
                positive_output: k!(Semicolon),
                match_any: StateBits {
                    modifiers: ModifierCombination::LSHIFT,
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                suppressed_modifiers: ModifierCombination::LSHIFT,
                options: ForkOptions::default(),
                ..Fork::empty()
            };
            let mut keyboard = create_test_keyboard_with_forks(fork, Fork::empty());
            let magic = Action::User(MagicAction::GuiOff.user_id());
            keyboard
                .keymap
                .set_action_at(KeyboardEventSource::key_pos(0, 0), 0, KeyAction::Single(magic));

            keyboard
                .process_action_key(
                    HidKeyCode::LShift,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 0, true),
                )
                .await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);
            assert!(keyboard.fork_states.iter().any(Option::is_some));

            // Drive the real magic action entry point directly so the fork's
            // "other key down" policy cannot mask the clear itself.
            keyboard
                .process_key_action_normal(magic, KeyboardEvent::key(0, 0, true))
                .await;
            assert!(keyboard.fork_states.iter().any(Option::is_some));
            assert!(keyboard.registered.is_empty());

            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            keyboard
                .process_action_key(
                    HidKeyCode::LShift,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 0, false),
                )
                .await;
            assert!(keyboard.registered.is_empty());
        });
    }

    #[test]
    fn magic_clear_preserves_release_of_a_fork_layer_output() {
        block_on(async {
            let fork = Fork {
                trigger: k!(Dot),
                negative_output: k!(Dot),
                positive_output: KeyAction::Single(Action::LayerOn(1)),
                match_any: StateBits {
                    modifiers: ModifierCombination::LSHIFT,
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                suppressed_modifiers: ModifierCombination::LSHIFT,
                options: ForkOptions::default(),
                ..Fork::empty()
            };
            let mut keyboard = create_test_keyboard_with_forks(fork, Fork::empty());
            keyboard
                .process_action_key(
                    HidKeyCode::LShift,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 0, true),
                )
                .await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert!(keyboard.keymap.is_layer_active(1));

            keyboard
                .process_key_action_normal(
                    Action::User(MagicAction::GuiOff.user_id()),
                    KeyboardEvent::key(0, 0, true),
                )
                .await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            keyboard
                .process_action_key(
                    HidKeyCode::LShift,
                    ModifierCombination::new(),
                    KeyboardEvent::key(3, 0, false),
                )
                .await;
            assert!(!keyboard.keymap.is_layer_active(1));
        });
    }

    #[test]
    fn test_fork_with_held_modifier() {
        let main = async {
            //{ trigger = "Dot", negative_output = "Dot", positive_output = "WM(Semicolon, LShift)", match_any = "LShift|RShift" },
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                positive_output: KeyAction::Single(Action::KeyWithModifier(
                    HidKeyCode::Semicolon,
                    ModifierCombination::default().with_left_shift(true),
                )),
                match_any: StateBits {
                    modifiers: ModifierCombination::default()
                        .with_left_shift(true)
                        .with_right_shift(true),
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                suppressed_modifiers: ModifierCombination::default()
                    .with_left_shift(true)
                    .with_right_shift(true),
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            //{ trigger = "Comma", negative_output = "Comma", positive_output = "Semicolon", match_any = "LShift|RShift" },
            let fork2 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: StateBits {
                    modifiers: ModifierCombination::default()
                        .with_left_shift(true)
                        .with_right_shift(true),
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                suppressed_modifiers: ModifierCombination::default()
                    .with_left_shift(true)
                    .with_right_shift(true),
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

            // Press Dot key, by itself it should emit '.'
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);

            // Release Dot key
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Press LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;

            // Press Dot key, with shift it should emit ':'
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::new().with_left_shift(true)
            );
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            //Release Dot key
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(
                keyboard.resolve_modifiers(false),
                ModifierCombination::new().with_left_shift(true)
            );

            // Release LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());

            // Press Comma key, by itself it should emit ','
            keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Comma);

            // Release Dot key
            keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Press LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;

            // Press Comma key, with shift it should emit ';' (shift is suppressed)
            keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
            assert_eq!(keyboard.resolve_modifiers(true), ModifierCombination::new());
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            // Release Comma key, shift is still held
            keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(
                keyboard.resolve_modifiers(false),
                ModifierCombination::new().with_left_shift(true)
            );

            // Release LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.held_modifiers(), ModifierCombination::new());
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
        };

        block_on(main);
    }

    #[test]
    fn test_fork_match_all_modifiers() {
        let main = async {
            // Ctrl+Shift (either side, QMK pairing) turns Dot into Semicolon
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: StateBits {
                    modifiers: ModifierCombination::from_bits(0x33), // LCtrl|LShift|RCtrl|RShift
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                options: ForkOptions::default().with_one_mod(false),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, Fork::empty());

            // Shift alone does not satisfy the AND condition
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;

            // Ctrl+Shift does
            keyboard.process_inner(KeyboardEvent::key(4, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            keyboard.process_inner(KeyboardEvent::key(4, 0, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        };

        block_on(main);
    }

    #[test]
    fn test_fork_layer_gate() {
        let main = async {
            let shifts = StateBits {
                modifiers: ModifierCombination::from_bits(0x22), // LShift|RShift
                leds: LedIndicator::default(),
                mouse: MouseButtons::default(),
            };
            // Only on layer 1: Shift turns F1 into F2
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::F1))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::F1))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::F2))),
                match_any: shifts,
                layers: 1 << 1,
                options: ForkOptions::default(),
                ..Fork::empty()
            };
            // Only on layer 1: Shift turns Kc1 into Kc2 — must not fire for
            // the Kc1 sourced from layer 0
            let fork2 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Kc1))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Kc1))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Kc2))),
                match_any: shifts,
                layers: 1 << 1,
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

            // Hold shift; Kc1 comes from layer 0, so its fork is gated off
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Kc1);
            keyboard.process_inner(KeyboardEvent::key(0, 1, false)).await;

            // Activate layer 1: the same key now sources F1, whose fork applies
            keyboard.process_inner(KeyboardEvent::key(4, 9, true)).await;
            keyboard.process_inner(KeyboardEvent::key(0, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::F2);
            keyboard.process_inner(KeyboardEvent::key(0, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            keyboard.process_inner(KeyboardEvent::key(4, 9, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        };

        block_on(main);
    }

    fn shifts() -> StateBits {
        StateBits {
            modifiers: ModifierCombination::from_bits(0x22), // LShift|RShift
            leds: LedIndicator::default(),
            mouse: MouseButtons::default(),
        }
    }

    #[test]
    fn test_fork_mid_hold_activation_and_deactivation() {
        let main = async {
            // QMK-default options: activate/deactivate while the trigger is held
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: shifts(),
                suppressed_modifiers: ModifierCombination::from_bits(0x22),
                options: ForkOptions::qmk_default(),
                ..Fork::empty()
            };
            // Negative-mod-up activation: Shift+Comma is Semicolon only without Alt
            let fork2 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: shifts(),
                match_none: StateBits {
                    modifiers: ModifierCombination::from_bits(0x44), // LAlt|RAlt
                    ..StateBits::default()
                },
                suppressed_modifiers: ModifierCombination::from_bits(0x22),
                options: ForkOptions::qmk_default(),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

            // Press Dot alone: negative branch
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);

            // Pressing LShift mid-hold activates the fork: Dot becomes Semicolon
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);
            // The shift is suppressed
            assert_eq!(keyboard.resolve_modifiers(true), ModifierCombination::new());

            // Releasing LShift mid-hold deactivates it: back to Dot
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);

            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Negative-mod-up: hold LShift + LAlt, Comma stays Comma
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(4, 2, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Comma);

            // Releasing LAlt activates the fork mid-hold
            keyboard.process_inner(KeyboardEvent::key(4, 2, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };

        block_on(main);
    }

    #[test]
    fn test_fork_deactivate_on_other_key_down() {
        let main = async {
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: shifts(),
                suppressed_modifiers: ModifierCombination::from_bits(0x22),
                options: ForkOptions::qmk_default(),
                ..Fork::empty()
            };
            // Same, but the negative output is not re-registered on deactivation
            let fork2 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Comma))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: shifts(),
                suppressed_modifiers: ModifierCombination::from_bits(0x22),
                options: ForkOptions::qmk_default().with_no_reregister_trigger(true),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

            // Shift+Dot: positive branch
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            // Pressing Q deactivates the fork: Dot is re-registered, Q joins it
            keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);
            assert!(keyboard.held_keycodes().contains(&HidKeyCode::Q));
            // The shift suppression is lifted
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::new().with_left_shift(true)
            );

            keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);

            // Shift+Comma with no_reregister: deactivation registers nothing
            keyboard.process_inner(KeyboardEvent::key(3, 8, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);
            keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
            assert!(!keyboard.held_keycodes().contains(&HidKeyCode::Semicolon));
            assert!(!keyboard.held_keycodes().contains(&HidKeyCode::Comma));
            assert!(keyboard.held_keycodes().contains(&HidKeyCode::Q));

            keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 8, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert!(keyboard.held_keycodes().iter().all(|k| *k == HidKeyCode::No));
        };

        block_on(main);
    }

    #[test]
    fn test_fork_default_options_latch_decision() {
        let main = async {
            // Default options (TOML forks): the decision is made at trigger
            // press and latched until release
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Dot))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Semicolon))),
                match_any: shifts(),
                suppressed_modifiers: ModifierCombination::from_bits(0x22),
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, Fork::empty());

            // Shift+Dot: positive branch
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            // Neither releasing the shift nor pressing another key changes the decision
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);
            keyboard.process_inner(KeyboardEvent::key(1, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Semicolon);

            keyboard.process_inner(KeyboardEvent::key(1, 1, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            assert!(keyboard.held_keycodes().iter().all(|k| *k == HidKeyCode::No));

            // And pressing the shift after the trigger doesn't activate it
            keyboard.process_inner(KeyboardEvent::key(3, 9, true)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::Dot);

            keyboard.process_inner(KeyboardEvent::key(3, 9, false)).await;
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
        };

        block_on(main);
    }

    #[test]
    fn test_fork_with_held_mouse_button() {
        let main = async {
            //{ trigger = "Z", negative_output = "MouseBtn5", positive_output = "C", match_any = "LCtrl|RCtrl|LShift|RShift", kept_modifiers="LShift|RShift" },
            let fork1 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::Z))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::MouseBtn5))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::C))),
                match_any: StateBits {
                    modifiers: ModifierCombination::default()
                        .with_left_ctrl(true)
                        .with_right_ctrl(true)
                        .with_left_shift(true)
                        .with_right_shift(true),
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default(),
                },
                suppressed_modifiers: ModifierCombination::default()
                    .with_left_ctrl(true)
                    .with_right_ctrl(true),
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            //{ trigger = "A", negative_output = "S", positive_output = "D", match_any = "MouseBtn5" },
            let fork2 = Fork {
                trigger: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
                negative_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::S))),
                positive_output: KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::D))),
                match_any: StateBits {
                    modifiers: ModifierCombination::default(),
                    leds: LedIndicator::default(),
                    mouse: MouseButtons::default().with_button5(true),
                },
                options: ForkOptions::default(),
                ..Fork::empty()
            };

            let mut keyboard = create_test_keyboard_with_forks(fork1, fork2);

            // disable th on a
            keyboard.keymap.set_action_at(
                KeyboardEventSource::Key(KeyPos { row: 2, col: 1 }),
                0,
                KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A))),
            );

            // Press Z key, by itself it should emit 'MouseBtn5'
            keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(keyboard.mouse.report.buttons, 1u8 << 4); // MouseBtn5

            // Release Z key
            keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(keyboard.mouse.report.buttons, 0);

            // Press LCtrl key
            keyboard.process_inner(KeyboardEvent::key(4, 0, true)).await;
            // Press LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, true)).await;
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::new().with_left_ctrl(true).with_left_shift(true)
            );

            // Press 'Z' key, with Ctrl it should emit 'C', with suppressed ctrl, but kept shift
            keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
            assert_eq!(
                keyboard.resolve_modifiers(true),
                ModifierCombination::new().with_left_shift(true)
            );
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::C);
            assert_eq!(keyboard.mouse.report.buttons, 0);

            // Release 'Z' key, suppression of ctrl is removed
            keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(
                keyboard.resolve_modifiers(false),
                ModifierCombination::new().with_left_ctrl(true).with_left_shift(true)
            );

            // Release LCtrl key
            keyboard.process_inner(KeyboardEvent::key(4, 0, false)).await;
            assert_eq!(
                keyboard.resolve_modifiers(false),
                ModifierCombination::new().with_left_shift(true)
            );

            // Release LShift key
            keyboard.process_inner(KeyboardEvent::key(3, 0, false)).await;
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());

            // Press 'A' key, by itself it should emit 'S'
            keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::S);

            // Release 'A' key
            keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(keyboard.resolve_modifiers(false), ModifierCombination::new());
            assert_eq!(keyboard.mouse.report.buttons, 0);

            // Under embassy-time/mock-driver (the test config), `Timer::after`
            // would never resolve here because nothing else drives the clock.
            // Bump virtual time directly.
            embassy_time::MockDriver::get().advance(Duration::from_millis(200));

            // Press Z key, by itself it should emit 'MouseBtn5'
            keyboard.process_inner(KeyboardEvent::key(3, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
            assert_eq!(keyboard.mouse.report.buttons, 1u8 << 4); // MouseBtn5 //this fails, but ok in debug - why?

            // Press 'A' key, with 'MouseBtn5' it should emit 'D'
            keyboard.process_inner(KeyboardEvent::key(2, 1, true)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::D);

            // Release Z (MouseBtn1) key, 'D' is still held
            keyboard.process_inner(KeyboardEvent::key(3, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::D);

            // Release 'A' key -> releases 'D'
            keyboard.process_inner(KeyboardEvent::key(2, 1, false)).await;
            assert_eq!(keyboard.held_keycodes()[0], HidKeyCode::No);
        };

        block_on(main);
    }
}
