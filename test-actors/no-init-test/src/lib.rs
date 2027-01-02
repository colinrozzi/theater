//! A package with no `init`, run on its own as an actor: it starts all the
//! same, as there's nothing to do for it (`spawn_test`).

#![no_std]

extern crate alloc;

use packr_guest::{export, pack_types};

packr_guest::setup_guest!();

pack_types! {
    exports {
        theater:simple/no-init-test.double: func(n: u32) -> u32,
    }
}

#[export(name = "theater:simple/no-init-test.double")]
fn double(n: u32) -> u32 {
    n * 2
}
