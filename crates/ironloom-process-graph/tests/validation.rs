use ironloom_process_graph::{ProcessGraph, ProcessNode, RetryPolicy, Transition};

#[test]
fn graph_validation_rejects_unknown_transition_targets() {
    let graph = ProcessGraph::new(
        vec![ProcessNode::new("start", vec!["actor_id"])],
        vec![Transition::new("start", "missing", RetryPolicy::bounded(1))],
    );

    let error = graph
        .validate()
        .expect_err("unknown target should be rejected");
    assert!(error.to_string().contains("missing"));
}

#[test]
fn graph_validation_rejects_unbounded_retry_loops() {
    let graph = ProcessGraph::new(
        vec![ProcessNode::new("start", vec!["actor_id"])],
        vec![Transition::new("start", "start", RetryPolicy::unbounded())],
    );

    let error = graph
        .validate()
        .expect_err("unbounded retry should be rejected");
    assert!(error.to_string().contains("unbounded"));
}
