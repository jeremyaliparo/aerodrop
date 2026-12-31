pub mod identity;
pub mod io;
pub mod pairing;
pub mod paths;
pub mod protocol;
pub mod service;
pub mod target;
pub mod tls;
pub mod transfer;
pub mod trust;

pub use pairing::PairingQr;
pub use protocol::{BlockLayout, Entry, Message, PROTOCOL_VERSION};
pub use service::{
    Direction, Event, PairingQrInfo, PeerInfo, SendItem, Service, ServiceConfig, ServiceHandle,
    TrustedInfo,
};
pub use target::{DirTarget, ReceiveTarget};
pub use transfer::{
    connect_and_send, pair, HelloParams, PairedInfo, ProgressFn, SendOutcome, BLOCK_SIZE,
    DEFAULT_BLOCK_SIZE, DEFAULT_STREAMS,
};
pub use trust::{TrustStore, TrustedDevice};
