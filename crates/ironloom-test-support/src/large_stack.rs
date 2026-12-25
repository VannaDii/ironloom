//! Runs a test whose own function is too large for the stack of a test thread.
use std::future::Future;

/// Rust gives a test thread 2 MiB. Without optimization, the largest tests need more than that
/// together with the product functions that they call.
const STACK_BYTES: usize = 8 * 1024 * 1024;

/// Runs the test on a thread of its own with a larger stack, in a runtime like the one that
/// `#[tokio::test]` makes. A panic in the test fails the test.
pub fn on_large_stack<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    // The name of a test is the name of its thread, and a panic message begins with it.
    let name = std::thread::current().name().unwrap_or("test").to_owned();
    let finished = std::thread::Builder::new()
        .name(name)
        .stack_size(STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the runtime of a test should start")
                .block_on(test());
        })
        .expect("the thread of a test should start")
        .join();
    if let Err(panic) = finished {
        std::panic::resume_unwind(panic);
    }
}
