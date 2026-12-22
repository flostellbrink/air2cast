//! Multicast DNS (RFC 6762) and DNS-SD (RFC 6763) over IPv4, without a
//! system daemon.

mod browser;
mod dns;
mod net;
mod responder;

pub use browser::{Browser, Event, Instance, browse, find};
pub use dns::Txt;
pub use responder::{Responder, Service};
