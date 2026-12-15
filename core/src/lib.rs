//! Ferry core: LAN file transfer engine (QUIC + FerryCC, TCP fallback, adaptive zstd,
//! resumable journals) and the app-facing Node used by the Windows and iPad shells.
pub mod cc;
pub mod ffi;
pub mod net;
pub mod node;
pub mod plat;
pub mod proto;
pub mod quic;
pub mod recv;
pub mod send;
pub mod usb;
