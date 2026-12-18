// SM62 firmware: ONE image for both halves. The physical hand (which half this
// is) is latched from GP29 at chip_init -- the same pin the ergohaven QMK
// firmwares read via SPLIT_HAND_PIN -- while the role is elected at run time:
// whichever half's USB the host configures becomes primary (USB host, split
// central), so the cable may plug into either half. Ported from
// feat/phenom-universal-fw (PR #97), minus the K:04 modules (no encoders,
// trackball, touchpad or pointing on this board).

mod fonts {
    // Generated: only the fonts a screen actually uses are linked, the rest warn.
    #![allow(dead_code)]
    include!(concat!(env!("OUT_DIR"), "/fonts.rs"));
}
mod display;
mod display_task;
mod layout;
mod orbit;
mod orbit_gen;
mod render;
mod role;
mod screens;
pub mod settings;
mod stars;

// 30 MHz: a full 240x280 flush is ~36 ms at this rate (measured in the dead
// rmk_sm62 project); the 50 ms orbit cadence needs the headroom.
const SPI_FREQ_HZ: u32 = 30_000_000;

// The physical hand latch for this half: set at `chip_init` (before any
// compiled hardware is initialized) and read wherever hand-dependent behaviour
// is needed.
static IS_RIGHT: ::core::sync::atomic::AtomicU8 = ::core::sync::atomic::AtomicU8::new(0);

#[inline]
fn set_runtime_hand(right: bool) {
    IS_RIGHT.store(right as u8, ::core::sync::atomic::Ordering::Relaxed);
}

#[inline]
fn runtime_is_right() -> bool {
    IS_RIGHT.load(::core::sync::atomic::Ordering::Relaxed) != 0
}

macro_rules! sm62 {
    () => {
        #[rmk::macros::rmk_central]
        mod keyboard {
            #[Overwritten(chip_init)]
            fn init_chip() {
                let config = ::embassy_rp::config::Config::default();
                let mut p = ::embassy_rp::init(config);
                // Physical hand latch: GP29 high = left half, low = right half
                // (the same pin the ergohaven QMK firmwares read via SPLIT_HAND_PIN).
                let hand_pin = ::embassy_rp::gpio::Input::new(p.PIN_29, ::embassy_rp::gpio::Pull::None);
                crate::set_runtime_hand(!hand_pin.is_high());
            }

            // The split-peripheral role never allocates keyboard subscribers;
            // the primary branch builds its Keyboard by hand in `run`.
            #[Overwritten(keyboard)]
            fn defer_keyboard() {}

            #[register_processor]
            fn display_task() -> crate::display_task::DisplayTask {
                let mut config = ::embassy_rp::spi::Config::default();
                config.frequency = $crate::SPI_FREQ_HZ;
                config.polarity = ::embassy_rp::spi::Polarity::IdleLow;
                config.phase = ::embassy_rp::spi::Phase::CaptureOnFirstTransition;
                let spi = ::embassy_rp::spi::Spi::new_txonly(p.SPI0, p.PIN_2, p.PIN_3, p.DMA_CH0, Irqs, config);
                crate::display_task::DisplayTask::new(
                    spi,
                    ::embassy_rp::gpio::Output::new(p.PIN_6, ::embassy_rp::gpio::Level::High),
                    ::embassy_rp::gpio::Output::new(p.PIN_5, ::embassy_rp::gpio::Level::Low),
                    ::embassy_rp::gpio::Output::new(p.PIN_4, ::embassy_rp::gpio::Level::High),
                    ::embassy_rp::gpio::Output::new(p.PIN_7, ::embassy_rp::gpio::Level::High),
                )
            }

            // Role from the USB cable, not the hand: both halves run the codegen
            // USB driver and race the host's configuration against a 2 s
            // deadline; the half that gets configured becomes the split central,
            // the other disables its transport and becomes the peripheral. The
            // GP29 latch still decides the physical hand -- the matrix row offset
            // and the display hand are hand properties, not role ones.
            #[Overwritten(entry)]
            async fn run() {
                use ::rmk::core_traits::Runnable;
                use ::embassy_futures::select::{select, Either};
                let is_right = crate::runtime_is_right();
                let remote = crate::role::matrix_config(!is_right, ROW, COL);
                let offset = if is_right { (ROW / 2) as u8 } else { 0 };
                let mut usb_transport = ::rmk::usb::UsbTransport::new(driver, rmk_config.device_config)
                    .with_host_service(&host_service);
                {
                    // Keep this future pinned through election and the whole primary session.
                    let mut usb = ::core::pin::pin!(usb_transport.run());
                    let primary = match select(usb.as_mut(), crate::role::primary(
                        ::rmk::usb::wait_for_usb_configuration(),
                        ::embassy_time::Timer::after_secs(2),
                    )).await {
                        Either::First(_) => unreachable!(),
                        Either::Second(primary) => primary,
                    };
                    if primary {
                        let mut keyboard = ::rmk::keyboard::Keyboard::new(&keymap);
                        // watchdog_runner feeds the RP2040 watchdog the codegen starts at
                        // boot (cargo "watchdog" feature, not toml): default_runner calls
                        // wdt.start() with an 8 s timeout, so an unfed watchdog resets the
                        // chip ~8 s after every boot -- the reset loop. display_task drives
                        // the per-half ST7789 screen.
                        ::rmk::join_all!(
                            usb.as_mut(),
                            ::rmk::run_all!(storage, keyboard, watchdog_runner, display_task),
                            crate::run_primary_matrix(&mut matrix, offset),
                            ::rmk::split::central::run_peripheral_manager(0, uart0, remote),
                        )
                        .await;
                        unreachable!();
                    }
                }
                // Embassy requires disable after cancellation before any USB reuse.
                usb_transport.disable().await;
                // Subscribe before the split service can publish its first status.
                use ::rmk::event::{EventSubscriber, SubscribableEvent};
                let mut peer_status = ::rmk::event::ConnectionStatusChangeEvent::subscriber();
                let recovery = async {
                    let connected = async {
                        loop {
                            let status = peer_status.next_event().await.0;
                            if matches!(status.usb, ::rmk::types::connection::UsbState::Configured
                                | ::rmk::types::connection::UsbState::Suspended) { break; }
                        }
                    };
                    if matches!(select(connected, ::embassy_time::Timer::after_secs(3)).await, Either::Second(())) {
                        // Retry election after a slow host or a missing primary, as QMK does.
                        ::cortex_m::peripheral::SCB::sys_reset();
                    }
                    ::core::future::pending::<()>().await;
                };
                ::rmk::join_all!(
                    recovery,
                    crate::run_peripheral_matrix(&mut matrix),
                    ::rmk::run_all!(watchdog_runner, display_task),
                    ::rmk::split::peripheral::run_rmk_split_peripheral(uart0),
                )
                .await;
            }
        }
    };
}

/// Peripheral half: publish matrix events exactly as the matrix emits them —
/// they are already local, and the USB-primary side adds the link offset.
async fn run_peripheral_matrix<M: rmk::input_device::InputDevice<Event = rmk::event::KeyboardEvent>>(
    matrix: &mut M,
) -> ! {
    loop {
        let event = matrix.read_event().await;
        // Non-blocking publish: a slow display subscriber must never park the
        // matrix scan (drop-oldest when the event queue is full).
        rmk::event::publish_event(event);
        embassy_futures::yield_now().await;
    }
}

/// USB-primary half: publish this half's local events with this half's global
/// row offset so the keyboard sees the full 10-row positional layout.
async fn run_primary_matrix<M: rmk::input_device::InputDevice<Event = rmk::event::KeyboardEvent>>(
    matrix: &mut M,
    offset: u8,
) -> ! {
    loop {
        let mut event = matrix.read_event().await;
        if let ::rmk::event::KeyboardEventSource::Key(mut pos) = event.source {
            pos.row = pos.row.saturating_add(offset);
            event.source = ::rmk::event::KeyboardEventSource::Key(pos);
        }
        // Non-blocking publish, see run_peripheral_matrix.
        rmk::event::publish_event(event);
        embassy_futures::yield_now().await;
    }
}
