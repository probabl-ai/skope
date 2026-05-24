//! WebSocket transport: per-workspace daemon listening on UDS and TCP.
//!
//! See `design/03-transport.md` for the wire protocol. The accept loop and
//! state live in `core`; this module owns only the wire concerns.

pub mod proto;
pub mod tcp;
pub mod ws;
