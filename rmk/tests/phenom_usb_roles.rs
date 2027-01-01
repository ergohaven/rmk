#![cfg(feature = "split")]

#[path = "../../keyboards/phenom/src/role.rs"]
mod role;

use core::future::{pending, ready};

use embassy_futures::block_on;

#[test]
fn startup_elects_only_an_enumerated_usb_half() {
    assert!(block_on(role::primary(ready(()), pending())));
    assert!(!block_on(role::primary(pending(), ready(()))));
    assert!(
        block_on(role::primary(ready(()), ready(()))),
        "enumeration wins at the deadline"
    );
}

#[test]
fn module_identity_does_not_depend_on_usb_role() {
    assert_eq!(role::module_ids(false), (0, 2));
    assert_eq!(role::module_ids(true), (1, 3));
}
