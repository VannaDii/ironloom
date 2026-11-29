use super::*;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const REQUEST_WINDOW: Duration = Duration::from_secs(30);
const ORIGINAL_LEASE: Duration = Duration::from_secs(12);
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(15);
const CONFLICT_COMMAND_MS: &str = "3000";
const OBSERVATION_POLL: Duration = Duration::from_millis(20);

struct SiblingResponse {
    question: bool,
    denied: bool,
    conflict: bool,
    first_worker: std::sync::Mutex<Option<WorkerId>>,
    entered: AtomicUsize,
    changed: tokio::sync::Notify,
    first: tokio::sync::Semaphore,
    second: tokio::sync::Semaphore,
}
impl ironloom_models::providers::Provider for SiblingResponse {
    fn stream(
        &self,
        request: ironloom_models::factory::InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            let count = request
                .messages
                .iter()
                .filter(|message| message.tool_result.is_some())
                .count();
            let calls = if request.worker_id.as_str().ends_with("-root") {
                if count == 0 {
                    let mut calls = vec![
                        PolicyCall {
                            call: "sibling-first",
                            name: "workflow",
                            arguments: json!({"action":"delegate_task","task_id":"first"}),
                        },
                        PolicyCall {
                            call: "sibling-second",
                            name: "workflow",
                            arguments: json!({"action":"delegate_task","task_id":"second"}),
                        },
                    ];
                    if self.denied {
                        calls.insert(1,PolicyCall{call:"sibling-invalid",name:"workflow",arguments:json!({"action":"delegate_task","task_id":"not-approved"})});
                    }
                    calls
                } else {
                    vec![PolicyCall {
                        call: "sibling-root-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Both actual independently scoped siblings completed"}),
                    }]
                }
            } else {
                let first = request
                    .messages
                    .iter()
                    .any(|message| message.text.as_deref() == Some("First independent sibling"));
                if self.conflict && count > 0 {
                    return policy_calls(request, &[PolicyCall { call: "sibling-complete", name: "workflow", arguments: json!({"action":"complete","summary":"Original command accounted"}) }]).await;
                }
                if first {
                    *self.first_worker.lock().unwrap() = Some(request.worker_id.clone());
                }
                self.entered.fetch_add(1, Ordering::SeqCst);
                self.changed.notify_one();
                if first {
                    self.first.acquire().await.unwrap().forget()
                } else {
                    self.second.acquire().await.unwrap().forget()
                }
                vec![if self.conflict {
                    if first {
                        PolicyCall {
                            call: "sibling-command",
                            name: "command",
                            arguments: json!({"argv":["/bin/sh","-c","printf held; sleep 30"],"timeout_ms":CONFLICT_COMMAND_MS}),
                        }
                    } else {
                        PolicyCall {
                            call: "sibling-write",
                            name: "file",
                            arguments: json!({"action":"write","path":"shared/second.txt","contents":"must not overlap the actual command"}),
                        }
                    }
                } else if first && self.question {
                    PolicyCall {
                        call: "sibling-question",
                        name: "workflow",
                        arguments: json!({"action":"ask","text":"Which authorized implementation should follow?","choices":[],"allow_multiple":false,"allow_text":true}),
                    }
                } else {
                    PolicyCall {
                        call: "sibling-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Actual independent work completed"}),
                    }
                }]
            };
            policy_calls(request, &calls).await
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn case(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
    mode: &str,
) {
    let question = mode == "question";
    let denied = mode == "denied";
    let conflict = mode == "conflict";
    let helper_root = tempfile::tempdir().unwrap();
    let backend = if conflict {
        let helper = helper_root.path().join("sibling-command-helper");
        command_cases::prepare_scripted_helper(&helper).await;
        backend.clone().with_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(helper, "/usr/bin/bwrap".into()).unwrap(),
        ))
    } else {
        backend.clone()
    };
    let backend = &backend;
    let installation = backend.configuration(session.clone(), None).await.unwrap();
    let mut models = serde_json::to_value(&installation.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] =
        json!(REQUEST_WINDOW.as_millis().to_string());
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("sibling-{mode}-duration"),"project_id":null,"expected_revision":installation.revision,"changes":{"models":models}})).unwrap())).await.unwrap();
    let config = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    Box::pin(backend.configure(
        session.clone(),
        policy_command(
            &format!("sibling-{mode}-policy"),
            project,
            config.revision,
            json!({"required_gates":[],"reviewer_role_id":"product-manager"}),
        ),
    ))
    .await
    .unwrap();
    let conversation = Box::pin(
        backend.create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("sibling-{mode}-conversation"),"project_id":project}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("sibling-{mode}-input"),"project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Coordinate two independent approved tasks"}}})).unwrap())).await.unwrap();
    let original = store
        .claim_next(node, &id("sibling-plan"), REQUEST_WINDOW)
        .await
        .unwrap()
        .unwrap();
    Box::pin(backend.publish_plan(&original,serde_json::from_value(json!({"plan_id":format!("sibling-{mode}-plan"),"revision":"1","project_id":project,"scope":"Run independent authorized siblings","assumptions":[],"tasks":[{"task_id":"first","role_id":"product-manager","brief":"First independent sibling","write_files":[],"write_directories":if conflict {json!(["shared"])} else {json!([])},"depends_on":[]},{"task_id":"second","role_id":"product-manager","brief":"Second independent sibling","write_files":[],"write_directories":if conflict {json!(["shared"])} else {json!([])},"depends_on":[]}],"acceptance_criteria":["Keep actual owned siblings polled through waits"],"content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":if conflict {json!(["workspace.write","command.execute"])} else {json!([])}})).unwrap())).await.unwrap();
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("sibling-{mode}-approve"),"project_id":project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap())).await.unwrap();
    let claim = store
        .claim_next(node, &id("sibling-owned"), ORIGINAL_LEASE)
        .await
        .unwrap()
        .unwrap();
    let response = Arc::new(SiblingResponse {
        question,
        denied,
        conflict,
        first_worker: std::sync::Mutex::new(None),
        entered: AtomicUsize::new(0),
        changed: tokio::sync::Notify::new(),
        first: tokio::sync::Semaphore::new(0),
        second: tokio::sync::Semaphore::new(0),
    });
    let owned = Arc::new(backend.clone()).start_assignment(
        claim.clone(),
        BTreeMap::from([(
            id("fixture"),
            response.clone() as Arc<dyn ironloom_models::providers::Provider>,
        )]),
    );
    tokio::time::timeout(OBSERVATION_TIMEOUT, async {
        while response.entered.load(Ordering::SeqCst) < if denied { 1 } else { 2 } {
            response.changed.notified().await
        }
    })
    .await
    .expect("both real independent provider calls must reach the hold together");
    let workspace = if conflict {
        let root = WorkerId::new(format!("{}-root", claim.assignment_id.as_str())).unwrap();
        let workspace = backend.assignment_workspace(&claim, &root).await.unwrap();
        tokio::fs::create_dir_all(workspace.root().join("shared"))
            .await
            .unwrap();
        Some(workspace)
    } else {
        None
    };
    if mode == "control" {
        let snapshot = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        Box::pin(backend.command(
            session.clone(),
            control(
                "sibling-control-cancel",
                project,
                &claim.assignment_id,
                snapshot.revision.get(),
                "cancel",
            ),
        ))
        .await
        .unwrap();
        assert!(
            !owned.is_finished(),
            "control cannot drop already admitted held sibling requests"
        );
        response.first.add_permits(1);
        response.second.add_permits(1);
        let result = tokio::time::timeout(OBSERVATION_TIMEOUT, owned)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            ironloom_runtime::backend::AssignmentProgress::Controlled
        ));
        assert_eq!(
            response.entered.load(Ordering::SeqCst),
            2,
            "control cannot admit replacement sibling requests"
        );
        let current = backend.configuration(session.clone(), None).await.unwrap();
        Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"sibling-control-restore","project_id":null,"expected_revision":current.revision,"changes":{"models":installation.models}})).unwrap())).await.unwrap();
        return;
    }
    if denied {
        tokio::time::timeout(OBSERVATION_TIMEOUT,async {
            loop {
                let failed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.records dialog, jsonb_array_elements(dialog.body->'messages') message WHERE dialog.kind='role_dialog' AND dialog.assignment_id=$1 AND message->'tool_result'->>'tool_call_id'='sibling-invalid' AND message->'tool_result'->>'status'='failed')")
                    .bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
                if failed {break}
                tokio::time::sleep(OBSERVATION_POLL).await;
            }
        }).await.expect("the later denied admission must retain its own actual failed call");
        assert_eq!(
            response.entered.load(Ordering::SeqCst),
            1,
            "a later delegation cannot cross the denied admission while an earlier sibling drains"
        );
        assert!(
            !owned.is_finished(),
            "denial cannot abandon the already-admitted sibling"
        );
        response.first.add_permits(1);
        tokio::time::timeout(OBSERVATION_TIMEOUT, async {
            while response.entered.load(Ordering::SeqCst) < 2 {
                response.changed.notified().await
            }
        })
        .await
        .expect("the remaining approved sibling can proceed after actual drain");
    } else {
        response.first.add_permits(1);
    }
    if conflict {
        let worker = response.first_worker.lock().unwrap().clone().unwrap();
        let process = id(&format!("command-{}-sibling-command", worker.as_str()));
        tokio::time::timeout(OBSERVATION_TIMEOUT, async {
            loop {
                if store
                    .process(&process)
                    .await
                    .unwrap()
                    .is_some_and(|record| {
                        record.state == ironloom_storage::postgres::processes::ProcessState::Running
                    })
                    && store
                        .events(&conversation.session.conversation_id, 0, 100)
                        .await
                        .unwrap()
                        .iter()
                        .any(|event| {
                            event["event"]["kind"] == "stdout"
                                && event["event"]["tool_call_id"] == "sibling-command"
                        })
                {
                    break;
                }
                tokio::time::sleep(OBSERVATION_POLL).await;
            }
        })
        .await
        .expect("the first sibling must hold actual command path ownership");
        response.second.add_permits(1);
        let result = tokio::time::timeout(OBSERVATION_TIMEOUT, owned)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(ServiceError::Conflict)),
            "overlapping source admission must retain its existing denial"
        );
        assert_eq!(
            store.process(&process).await.unwrap().unwrap().state,
            ironloom_storage::postgres::processes::ProcessState::Stopped,
            "a denied sibling cannot abandon an admitted command"
        );
        assert!(
            !workspace
                .as_ref()
                .unwrap()
                .root()
                .join("shared/second.txt")
                .exists()
        );
    } else if !question {
        response.second.add_permits(1);
        let progress = tokio::time::timeout(OBSERVATION_TIMEOUT, owned)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            progress,
            ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(_)
        ));
    } else {
        let caller = tokio::spawn(owned);
        tokio::time::timeout(OBSERVATION_TIMEOUT,async {
            loop {
                let saved:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.records WHERE kind='role_call' AND assignment_id=$1 AND body->'effect'->>'kind'='question')").bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
                if saved {break}
                tokio::time::sleep(OBSERVATION_POLL).await;
            }
        }).await.expect("actual child question intent must stop further admissions");
        caller.abort();
        let _ = caller.await;
        tokio::time::timeout(RENEWAL_TIMEOUT, async {
            loop {
                let now: i64 = sqlx::query_scalar(
                    "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                )
                .fetch_one(&gate.pool)
                .await
                .unwrap();
                if now as u64 > claim.expires_at_ms.get() {
                    break;
                }
                tokio::time::sleep(OBSERVATION_POLL).await;
            }
        })
        .await
        .unwrap();
        let renewed:bool=sqlx::query_scalar("SELECT claim_instance=$2 AND fence=$3::numeric AND lease_expires_at>clock_timestamp() FROM ironloom.dispatch WHERE assignment_id=$1").bind(claim.assignment_id.as_str()).bind(claim.instance.as_str()).bind(claim.fence.get().to_string()).fetch_one(&gate.pool).await.unwrap();
        assert!(
            renewed,
            "the same detached owner must renew while the earlier sibling drains"
        );
        let waiting = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        assert!(
            waiting.pending_questions.is_empty(),
            "question publication cannot yield while another actual request is held"
        );
        response.second.add_permits(1);
        tokio::time::timeout(OBSERVATION_TIMEOUT, async {
            loop {
                let snapshot = backend
                    .snapshot(
                        session.clone(),
                        conversation.session.conversation_id.clone(),
                    )
                    .await
                    .unwrap();
                if !snapshot.pending_questions.is_empty() {
                    break;
                }
                tokio::time::sleep(OBSERVATION_POLL).await;
            }
        })
        .await
        .expect("genuine question must publish after the admitted sibling is actually observed");
        assert_eq!(
            response.entered.load(Ordering::SeqCst),
            2,
            "a wait cannot admit a replacement sibling request"
        );
    }
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    Box::pin(backend.command(
        session.clone(),
        control(
            &format!("sibling-{mode}-cancel"),
            project,
            &claim.assignment_id,
            snapshot.revision.get(),
            "cancel",
        ),
    ))
    .await
    .unwrap();
    if question {
        let cleanup = store
            .claim_next(node, &id("sibling-question-cleanup"), REQUEST_WINDOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleanup.assignment_id, claim.assignment_id);
        assert!(
            backend
                .reconcile_control_boundary(&cleanup)
                .await
                .unwrap()
                .is_some()
        );
    } else {
        backend.reconcile_control_boundary(&claim).await.unwrap();
    }
    let current = backend.configuration(session.clone(), None).await.unwrap();
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("sibling-{mode}-restore"),"project_id":null,"expected_revision":current.revision,"changes":{"models":installation.models}})).unwrap())).await.unwrap();
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
) {
    for mode in ["overlap", "question", "denied", "conflict", "control"] {
        Box::pin(case(backend, store, session, project, node, gate, mode)).await;
    }
}
