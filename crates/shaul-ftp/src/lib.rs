//! FTP support for shaul.
//!
//! The [`FtpParser`] turns `ftp://`, explicit `ftps://` and implicit
//! `ftpsi://` links into a single-file
//! [`ResourceKind::Custom`](shaul_core::ResourceKind::Custom) resource, and
//! [`FtpBackend`] transfers it with `suppaftp`. `ftps://` upgrades both the
//! control and data connections with `AUTH TLS`; `ftpsi://` starts TLS
//! immediately and negotiates `PBSZ 0`/`PROT P` for the data connection. FTP
//! has no Range requests, so the backend is single-stream; it uses `SIZE`,
//! `MDTM` and `REST` for conservative resume when the server supports them.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Single-stream FTP download backend.
pub mod backend;
/// Parser for `ftp://`, `ftps://` and `ftpsi://` links.
pub mod parser;

pub use backend::FtpBackend;
pub use parser::{FTP_PROTOCOL, FtpParser};

use shaul_core::{ParserRegistry, Router, backend_arc, parser_arc};

/// Build a router containing only the FTP parser and backend.
pub fn default_router() -> Router {
    let parsers = ParserRegistry::new().with(parser_arc(FtpParser));
    Router::new(parsers, vec![backend_arc(FtpBackend::new())])
}
