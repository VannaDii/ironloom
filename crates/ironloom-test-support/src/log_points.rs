//! Keeps the log points of the product on for a test that records them.
use std::sync::OnceLock;
use tracing::{Dispatch, subscriber::NoSubscriber};

/// Call this in a test that records logs or spans with a subscriber of its own.
///
/// While a program has one subscriber, `tracing` asks only the thread that reaches a log point
/// first whether anyone listens, and keeps the answer for the whole program. Beside other tests
/// that is often a thread without a subscriber, and the recording test then misses the log point.
/// With a second subscriber, `tracing` asks all of them.
pub fn keep_log_points_on() {
    static SECOND: OnceLock<Dispatch> = OnceLock::new();
    SECOND.get_or_init(|| Dispatch::new(NoSubscriber::default()));
}
