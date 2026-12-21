//! Pure logic: no Windows calls anywhere in this tree.
//! Everything here is unit-tested on any host.

pub mod codec;
pub mod config;
pub mod confirm;
pub mod diag;
pub mod fmt;
pub mod game;
pub mod glyph;
pub mod guard;
pub mod layout;
pub mod pkt;
pub mod policy;
pub mod rate;
pub mod sched;
pub mod settings;
pub mod shape;
pub mod usage;
