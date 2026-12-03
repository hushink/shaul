//! BitTorrent parser and leech-only backend for shaul.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Leech-only BitTorrent backend backed by librqbit.
pub mod backend;
/// BitTorrent backend configuration.
pub mod config;
/// Parser for magnet links, info hashes and local `.torrent` files.
pub mod parser;
/// BitTorrent protocol identifiers, resource metadata and source type.
pub mod resource;

pub use backend::BtBackend;
pub use config::{BtConfig, BtConfigBuilder};
pub use parser::TorrentParser;
pub use resource::{BT_PROTOCOL, BitTorrentSource, META_MAGNET, META_TORRENT_PATH};
