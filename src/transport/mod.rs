//! WebSocket transport: per-workspace daemon listening on a UDS.
//!
//! See `design/03-transport.md` for the wire protocol.

pub mod proto;
pub mod server;
pub mod tcp;
