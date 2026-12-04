//! Fault injection actions.

/// One transport-level fault attached to a [`Route`](crate::Route).
///
/// Counted faults consume one unit per matching request; throttles apply to
/// every response. Faults are evaluated in the order they were added and the
/// first terminal action wins.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Fault {
    /// Respond with `status` for the next `count` requests.
    Status {
        /// HTTP status code to return.
        status: u16,
        /// Number of requests affected.
        count: usize,
        /// Optional `Retry-After` header value in seconds.
        retry_after: Option<u64>,
    },
    /// Send at most `after` body bytes and close the connection for the next
    /// `count` requests, simulating a dropped connection.
    Truncate {
        /// Number of body bytes to send before closing.
        after: u64,
        /// Number of requests affected.
        count: usize,
    },
    /// Delay response headers by `millis` for the next `count` requests.
    Delay {
        /// Delay in milliseconds.
        millis: u64,
        /// Number of requests affected.
        count: usize,
    },
    /// Redirect the next `count` requests to `location`.
    Redirect {
        /// `Location` header value.
        location: String,
        /// Number of requests affected.
        count: usize,
    },
    /// Require a `name: value` header on every request, answering 401
    /// otherwise.
    RequireHeader {
        /// Header name (case-insensitive).
        name: String,
        /// Required header value.
        value: String,
    },
    /// Close the connection without a response for the next `count` requests.
    Reset {
        /// Number of requests affected.
        count: usize,
    },
    /// Pace every response body at `bytes_per_sec`.
    Throttle {
        /// Target body rate in bytes per second.
        bytes_per_sec: u64,
    },
    /// Pace response bodies at `bytes_per_sec` only on the given connection.
    ThrottleConnection {
        /// Zero-based connection id, assigned in accept order.
        connection: u64,
        /// Target body rate in bytes per second.
        bytes_per_sec: u64,
    },
}
