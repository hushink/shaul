//! Deterministic HTTP/1.1 test server used by shaul integration tests.
//!
//! The server generates content on demand from a seed, so a test can verify
//! any byte range without storing the whole file. Routes can inject transport
//! faults (status errors, truncated bodies, throttling, redirects, auth
//! requirements) and every request is recorded for assertions.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod content;
pub mod fault;
pub mod route;
pub mod server;

pub use content::{pattern, pattern_byte, pattern_range};
pub use fault::Fault;
pub use route::Route;
pub use server::{RequestRecord, ServerStats, TestServer, TestServerBuilder};
