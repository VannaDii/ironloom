use super::*;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const REQUEST_WINDOW: Duration = Duration::from_secs(120);
const ORIGINAL_LEASE: Duration = Duration::from_secs(90);
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(55);
const OBSERVATION_LOCK: i64 = 1622199236;
const OBSERVATION_POLL: Duration = Duration::from_millis(20);

struct SiblingResponse {
    question: bool,
    denied: bool,
    observation: bool,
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
                if self.observation
                    && request
                        .messages
                        .iter()
                        .any(|message| message.text.as_deref() == Some("Third independent sibling"))
                {
                    self.entered.fetch_add(1, Ordering::SeqCst);
                    return policy_calls(request,&[PolicyCall {call:"sibling-third-complete",name:"workflow",arguments:json!({"action":"complete","summary":"Original registration completed"})}]).await;
                }
                if self.observation && count > 0 {
                    return policy_calls(request,&[PolicyCall {call:"sibling-observation-complete",name:"workflow",arguments:json!({"action":"complete","summary":"Original denied child call observed"})}]).await;
                }
                self.entered.fetch_add(1, Ordering::SeqCst);
                self.changed.notify_one();
                if first {
                    self.first.acquire().await.unwrap().forget()
                } else {
                    self.second.acquire().await.unwrap().forget()
                }
                vec![if self.observation && first {
                    PolicyCall {
                        call: "sibling-inline-third",
                        name: "workflow",
                        arguments: json!({"action":"delegate_task","task_id":"third"}),
                    }
                } else if self.observation && !first {
                    PolicyCall {
                        call: "sibling-observation-denied",
                        name: "workflow",
                        arguments: json!({"action":"delegate_task","task_id":"not-approved"}),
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
    let mut plan = json!({"plan_id":format!("sibling-{mode}-plan"),"revision":"1","project_id":project,"scope":"Run independent authorized siblings","integration_order":[],"assumptions":[],"tasks":[{"task_id":"first","role_id":"product-manager","brief":"First independent sibling","write_files":[],"write_directories":if conflict {json!(["shared"])} else {json!([])},"depends_on":[]},{"task_id":"second","role_id":"product-manager","brief":"Second independent sibling","write_files":[],"write_directories":if conflict {json!(["shared"])} else {json!([])},"depends_on":[]}],"acceptance_criteria":["Keep actual owned siblings polled through waits"],"content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":if conflict {json!(["workspace.write"])} else {json!([])}});
    if mode == "observation" {
        plan["tasks"].as_array_mut().unwrap().push(json!({"task_id":"third","role_id":"product-manager","brief":"Third independent sibling","write_files":[],"write_directories":[],"depends_on":[]}));
    }
    Box::pin(backend.publish_plan(&original, serde_json::from_value(plan).unwrap()))
        .await
        .unwrap();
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
        observation: mode == "observation",
        entered: AtomicUsize::new(0),
        changed: tokio::sync::Notify::new(),
        first: tokio::sync::Semaphore::new(0),
        second: tokio::sync::Semaphore::new(0),
    });
    let observation_guard = if mode == "observation" {
        *gate.sibling_registration.lock().unwrap() = Some(claim.assignment_id.clone());
        response.first.add_permits(1);
        Some(arm_observation(gate).await)
    } else {
        None
    };
    let owned = Arc::new(backend.clone()).start_assignment(
        claim.clone(),
        BTreeMap::from([(
            id("fixture"),
            response.clone() as Arc<dyn ironloom_models::providers::Provider>,
        )]),
    );
    tokio::time::timeout(OBSERVATION_TIMEOUT, async {
        while response.entered.load(Ordering::SeqCst) < if denied || conflict { 1 } else { 2 } {
            response.changed.notified().await
        }
    })
    .await
    .expect("both real independent provider calls must reach the hold together");
    if let Some(guard) = observation_guard {
        observe_while_blocked(store, gate, &response, &claim, guard).await;
    }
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
    if denied || conflict {
        let failed_call = if conflict {
            "sibling-second"
        } else {
            "sibling-invalid"
        };
        tokio::time::timeout(OBSERVATION_TIMEOUT,async {
            loop {
                let failed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.records dialog, jsonb_array_elements(dialog.body->'messages') message WHERE dialog.kind='role_dialog' AND dialog.assignment_id=$1 AND message->'tool_result'->>'tool_call_id'=$2 AND message->'tool_result'->>'status'='failed')")
                    .bind(claim.assignment_id.as_str()).bind(failed_call).fetch_one(&gate.pool).await.unwrap();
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
        if mode != "observation" {
            response.first.add_permits(1);
        }
        if !conflict {
            tokio::time::timeout(OBSERVATION_TIMEOUT, async {
                while response.entered.load(Ordering::SeqCst) < 2 {
                    response.changed.notified().await
                }
            })
            .await
            .expect("the remaining approved sibling can proceed after actual drain");
        }
    } else {
        response.first.add_permits(1);
    }
    if !question {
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
        if conflict {
            assert_eq!(
                response.entered.load(Ordering::SeqCst),
                1,
                "the conflicting provider must never be admitted"
            );
            let untouched:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.records task WHERE task.kind='plan_task_worker' AND task.assignment_id=$1 AND task.body->'task'->>'task_id'='second' AND NOT EXISTS(SELECT 1 FROM ironloom.records admitted WHERE admitted.record_id=task.record_id AND admitted.kind IN ('role_scope','role_worker','role_dialog','role_outcome')))")
                .bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
            assert!(
                untouched,
                "a conflicting task may retain its original mapping but no scope, worker, dialog or effect"
            );
        }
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
        let mut renewals = store
            .subscribe_current_changes(
                ironloom_storage::postgres::changes::ChangeScope::Assignment(
                    claim.assignment_id.clone(),
                ),
            )
            .await
            .unwrap();
        let confirmed = store.observe_claim(&claim).await.unwrap();
        require_next_renewal(&mut renewals, &claim, confirmed.claim.expires_at_ms.get()).await;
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

async fn arm_observation(gate: &SchedulerGate) -> sqlx::Transaction<'static, sqlx::Postgres> {
    sqlx::raw_sql(r#"
CREATE FUNCTION sibling_step_observation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.kind='role_dialog'
  AND NEW.body->'messages' @> '[{"tool_result":{"tool_call_id":"sibling-observation-denied","status":"failed"}}]'::jsonb
  AND NOT (OLD.body->'messages' @> '[{"tool_result":{"tool_call_id":"sibling-observation-denied","status":"failed"}}]'::jsonb)
 THEN PERFORM pg_advisory_xact_lock(1622199236); END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER sibling_step_observation BEFORE UPDATE ON ironloom.records FOR EACH ROW EXECUTE FUNCTION sibling_step_observation();
"#).execute(&gate.pool).await.unwrap();
    let mut guard = gate.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(OBSERVATION_LOCK)
        .execute(&mut *guard)
        .await
        .unwrap();
    guard
}

async fn observe_while_blocked(
    store: &Store,
    gate: &SchedulerGate,
    response: &SiblingResponse,
    claim: &ironloom_storage::postgres::dispatch::DispatchLease,
    guard: sqlx::Transaction<'static, sqlx::Postgres>,
) {
    tokio::time::timeout(OBSERVATION_TIMEOUT, gate.sibling_held.notified())
        .await
        .expect("the third actual registration must be admitted and held outside database locks");
    response.second.add_permits(1);
    tokio::time::timeout(OBSERVATION_TIMEOUT,async {
        loop {
            let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid::bigint=$1 AND NOT granted)").bind(OBSERVATION_LOCK).fetch_one(&gate.pool).await.unwrap();
            if waiting { break }
            tokio::time::sleep(OBSERVATION_POLL).await;
        }
    }).await.expect("the real failed-call result transaction must reach its trigger");
    let pool = gate.pool.clone();
    let lock = tokio::spawn(async move {
        let mut transaction = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE ironloom.records IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction
    });
    tokio::time::timeout(OBSERVATION_TIMEOUT,async {
        loop {
            let queued:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND query='LOCK TABLE ironloom.records IN ACCESS EXCLUSIVE MODE' AND cardinality(pg_blocking_pids(pid))>0)").fetch_one(&gate.pool).await.unwrap();
            if queued { break }
            tokio::time::sleep(OBSERVATION_POLL).await;
        }
    }).await.expect("the observation barrier must queue behind the actual result transaction");
    guard.rollback().await.unwrap();
    let barrier = tokio::time::timeout(OBSERVATION_TIMEOUT, lock)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(OBSERVATION_TIMEOUT,async {
        loop {
            let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND query='SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2' AND cardinality(pg_blocking_pids(pid))>0)").fetch_one(&gate.pool).await.unwrap();
            if waiting { break }
            tokio::time::sleep(OBSERVATION_POLL).await;
        }
    }).await.expect("the actual post-Step saved-call observation must be blocked");
    let mut renewals = store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::Assignment(
                claim.assignment_id.clone(),
            ),
        )
        .await
        .unwrap();
    let confirmed = store.observe_claim(claim).await.unwrap();
    let completed:bool=sqlx::query_scalar("SELECT count(*)=3 AND bool_and(state='completed') FROM ironloom.inference_requests WHERE assignment_id=$1").bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
    assert!(
        completed,
        "no independently owned inference task may supply the decisive progress or renewal"
    );
    gate.sibling_resume.add_permits(1);
    tokio::time::timeout(OBSERVATION_TIMEOUT, async {
        while !gate.sibling_progressed.load(Ordering::SeqCst) {
            gate.sibling_progress.notified().await;
        }
    })
    .await
    .expect("a blocked saved-call read must not stop the already admitted inline registration");
    require_next_renewal(&mut renewals, claim, confirmed.claim.expires_at_ms.get()).await;
    assert_eq!(
        response.entered.load(Ordering::SeqCst),
        2,
        "a blocked observation cannot admit replacement provider requests"
    );
    barrier.rollback().await.unwrap();
    gate.sibling_finish.add_permits(1);
    sqlx::raw_sql("DROP TRIGGER sibling_step_observation ON ironloom.records; DROP FUNCTION sibling_step_observation()").execute(&gate.pool).await.unwrap();
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
) {
    for mode in [
        "overlap",
        "question",
        "denied",
        "conflict",
        "control",
        "observation",
    ] {
        Box::pin(case(backend, store, session, project, node, gate, mode)).await;
    }
}

// A genuine renewal fact carries the exact original fence and database-confirmed deadline.
// Receiving it is distinct from the decisive inline-registration progress assertion above.
async fn require_next_renewal(
    changes: &mut ironloom_storage::postgres::changes::ChangeSubscription,
    original: &ironloom_storage::postgres::dispatch::DispatchLease,
    previous_deadline: u64,
) {
    use ironloom_storage::postgres::changes::{Change, ChangeDelivery, LeaseTransition};
    tokio::time::timeout(RENEWAL_TIMEOUT, async {
        loop {
            let ChangeDelivery::Change(event) = changes.next().await.unwrap() else {
                panic!("the original scoped renewal subscription must remain current");
            };
            if let Change::LeaseChanged {
                claim,
                transition: LeaseTransition::Renewed,
            } = event.change
            {
                assert_eq!(claim.assignment_id, original.assignment_id);
                assert_eq!(claim.project_id, original.project_id);
                assert_eq!(claim.node_id, original.node_id);
                assert_eq!(claim.instance, original.instance);
                assert_eq!(claim.fence, original.fence);
                if claim.expires_at_ms.get() > previous_deadline {
                    break;
                }
            }
        }
    })
    .await
    .expect("same actual owner must confirm its next renewal while admitted work drains");
}
