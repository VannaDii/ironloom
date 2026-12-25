//! The only test in this program: `tracing` keeps its answer about a log point for a whole program.
use ironloom_test_support::keep_log_points_on;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing::{
    Dispatch, Event, Metadata, Subscriber,
    span::{Attributes, Id, Record},
};

struct Recorder(Arc<AtomicUsize>);
impl Subscriber for Recorder {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn log_point() {
    tracing::info!("reached");
}

#[test]
fn a_thread_without_a_subscriber_does_not_turn_a_log_point_off_for_the_test_that_records() {
    let recorded = Arc::new(AtomicUsize::new(0));
    let recorder = Dispatch::new(Recorder(recorded.clone()));
    keep_log_points_on();
    std::thread::spawn(log_point).join().unwrap();
    assert_eq!(recorded.load(Ordering::SeqCst), 0);
    tracing::dispatcher::with_default(&recorder, log_point);
    assert_eq!(recorded.load(Ordering::SeqCst), 1);
}
