//! ED2K (eDonkey2000) link parsing and download-only backend for shaul.
//!
//! The backend is intentionally download-only: it never shares, seeds or
//! serves file data, and refuses upload requests from peers. HighID peers and
//! configured servers may use IPv4 or IPv6; LowID callbacks, SX2, `server.met`
//! and Kad remain IPv4-only. LowID peers are reached through server callbacks
//! when the configured listener port is reachable from the internet. Peer TCP
//! streams support eMule CryptLayer obfuscation when the source exchange entry
//! carries the peer's user hash. Configured servers are also queried for
//! sources over UDP, and servers that advertise an obfuscation port use
//! eMule's DH handshake for the TCP session. Kad source lookups are read-only,
//! use Kad2 UDP obfuscation for outgoing requests, and never publish or answer
//! DHT requests.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// AICH tree hashing for eMule corruption handling.
pub mod aich;
/// ED2K download backend for shaul.
pub mod backend;
/// Listener for LowID server callbacks.
pub mod callback;
/// ED2K backend configuration.
pub mod config;
/// eMule CryptLayer obfuscation for peer streams.
pub mod crypt;
/// ED2K hashing and AICH Base32 helpers.
pub mod hash;
/// Query-only Kad (Kademlia DHT) client and packet code.
pub mod kad;
/// Parsing of `ed2k://` file, server and server-list links.
pub mod link;
/// Decoding ED2K fields from a shaul resource's metadata map.
pub mod metadata;
/// Link parser that turns ED2K file links into shaul resources.
pub mod parser;
/// ED2K peer TCP session for downloading file ranges.
pub mod peer;
/// ED2K server and peer message payloads.
pub mod protocol;
/// ED2K server TCP session: login and source queries.
pub mod server;
/// Parsing of binary eMule `server.met` server lists.
pub mod server_met;
/// eD2K tag encoding and decoding.
pub mod tags;
/// ED2K server UDP source queries.
pub mod udp;
/// ED2K TCP packet framing and opcode constants.
pub mod wire;

pub use backend::Ed2kBackend;
pub use config::{Ed2kConfig, Ed2kConfigBuilder};
pub use parser::Ed2kParser;
