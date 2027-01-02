pub mod identity;
pub mod io;
pub mod lz4;
pub mod pairing;
pub mod paths;
pub mod protocol;
pub mod service;
pub mod target;
pub mod tls;
pub mod transfer;
pub mod trust;
#[cfg(feature = "updater")]
pub mod update;

pub use pairing::PairingQr;
pub use protocol::{
    BlockLayout, Entry, Message, INLINE_MAX_BYTES, MAX_TEXT_DROP_BYTES, PROTOCOL_V3,
    PROTOCOL_VERSION,
};
pub use service::{
    organized_receive_dir, sanitize_subfolder_name, Direction, Event, OrganizeMode, PairingQrInfo,
    PeerInfo, SendItem, Service, ServiceConfig, ServiceHandle, TrustedInfo,
};
pub use target::{DirTarget, ReceiveTarget};
pub use transfer::{
    connect_and_send, pair, HelloParams, PairedInfo, ProgressFn, SendOutcome, TransferControl,
    BLOCK_SIZE, DEFAULT_BLOCK_SIZE, DEFAULT_STREAMS,
};
pub use trust::{TrustStore, TrustedDevice};
