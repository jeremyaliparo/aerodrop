// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

pub mod identity;
pub mod io;
pub mod lz4;
pub mod pairing;
pub mod paths;
pub mod protocol;
pub mod resume;
pub mod service;
pub mod target;
pub mod tls;
pub mod transfer;
pub mod trust;
#[cfg(feature = "updater")]
pub mod update;
pub mod webdrop;

pub use io::BytesSource;
pub use pairing::PairingQr;
pub use paths::{available_disk_space, is_executable_or_script};
pub use protocol::{
    BlockLayout, Entry, Message, INLINE_MAX_BYTES, MAX_TEXT_DROP_BYTES, PROTOCOL_V3,
    PROTOCOL_VERSION,
};
pub use service::{
    compute_verification_code, list_network_interfaces, organized_receive_dir, parse_manual_addr,
    sanitize_subfolder_name, Direction, Event, NetInterfaceInfo, OfferDecision, OrganizeMode,
    PairingQrInfo, PeerInfo, ReceiveMode, SendItem, Service, ServiceConfig, ServiceHandle,
    TrustedInfo, DEFAULT_MAX_CONCURRENT_INCOMING, DEFAULT_PORT, DEFAULT_RECEIVE_MODE_TEN_MIN_SECS,
};
pub use resume::DEFAULT_RESUME_MIN_BYTES;
pub use webdrop::{
    collect_web_drop_files, generate_random_pin, validate_pin, WebDropFile, WebDropInfo,
    WebDropOptions, WebDropSource,
};
pub use target::{DirTarget, ReceiveTarget};
pub use transfer::{
    connect_and_send, pair, HelloParams, PairedInfo, ProgressFn, SendOutcome, TransferControl,
    BLOCK_SIZE, DEFAULT_BLOCK_SIZE, DEFAULT_STREAMS,
};
pub use trust::{TrustStore, TrustedDevice};
