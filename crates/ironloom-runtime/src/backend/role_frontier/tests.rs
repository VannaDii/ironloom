use super::*;

fn worker(value: &str) -> WorkerId {
    WorkerId::new(value).unwrap()
}
fn edge(child: &str) -> Node {
    Node {
        delegated: BTreeMap::from([(ToolCallId::new("original-call").unwrap(), worker(child))]),
        completed: None,
    }
}

#[test]
fn reusing_an_ancestor_cannot_turn_a_delegation_cycle_into_a_ready_sibling() {
    let nodes = BTreeMap::from([
        (worker("root"), edge("first")),
        (worker("first"), edge("second")),
        (worker("second"), Node::default()),
    ]);
    assert!(reaches(&nodes, &worker("root"), &worker("second")));
    assert!(reaches(&nodes, &worker("first"), &worker("second")));
    assert!(reaches(&nodes, &worker("second"), &worker("second")));
    assert!(!reaches(&nodes, &worker("second"), &worker("first")));
    assert!(!reaches(&nodes, &worker("first"), &worker("independent")));
}

#[test]
fn an_independent_worker_remains_eligible_even_when_another_branch_has_a_cycle() {
    let nodes = BTreeMap::from([
        (worker("first"), edge("second")),
        (worker("second"), edge("first")),
        (worker("independent"), Node::default()),
    ]);
    assert!(reaches(&nodes, &worker("first"), &worker("second")));
    assert!(!reaches(&nodes, &worker("first"), &worker("independent")));
}
