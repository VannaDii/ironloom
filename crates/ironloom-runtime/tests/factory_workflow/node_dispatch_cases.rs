use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NO_EXTRA_REQUEST: Duration = Duration::from_millis(100);
const BOUND: Duration = Duration::from_secs(15);

async fn request(listener: &tokio::net::TcpListener) -> (tokio::net::TcpStream, serde_json::Value) {
    tokio::time::timeout(BOUND, async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            received.extend_from_slice(&buffer[..count]);
            if let Some(position) = received.windows(4).position(|value| value == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&received[..position]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if received.len() >= position + 4 + length {
                    let payload = serde_json::from_slice(&received[position + 4..]).unwrap();
                    return (socket, payload);
                }
            }
        }
    })
    .await
    .unwrap()
}
async fn respond(socket: &mut tokio::net::TcpStream, id: &str, arguments: serde_json::Value) {
    let frames = [
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":id,"call_id":id,"name":"workflow"}}),
        json!({"type":"response.function_call_arguments.done","item_id":id,"arguments":arguments.to_string()}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/", listener.local_addr().unwrap());
    let current = backend.configuration(session.clone(), None).await.unwrap();
    let mut models = serde_json::to_value(&current.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] = json!("30000");
    backend.configure(session.clone(), serde_json::from_value(json!({
        "command_id":"node-dispatch-http-endpoint","project_id":null,"expected_revision":current.revision,
        "changes":{"endpoints":[{"provider":"fixture","base":base,"dialect":"responses","billing":"api_key","streaming":true,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],"models":models}
    })).unwrap()).await.unwrap();
    let backend = Arc::new(backend.clone().with_remote_http());
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(json!({
                "command_id":"node-dispatch-conversation","project_id":project
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let conversation_id = conversation.session.conversation_id.clone();
    let mut updates = store
        .subscribe_conversation(&conversation_id)
        .await
        .unwrap();
    // Register the real composition before publishing the public Input queue write.
    let dispatch = backend.start_node_dispatch().await.unwrap();
    backend.command(session.clone(), serde_json::from_value(json!({
        "command_id":"node-dispatch-input","project_id":project,"expected_revision":conversation.revision,
        "action":{"type":"input","data":{"conversation_id":conversation_id,"text":"Ask for exact operator input before continuing"}}
    })).unwrap()).await.unwrap();
    let (mut socket, first) = request(&listener).await;
    assert_eq!(first["model"], "scripted");
    respond(&mut socket, "node-dispatch-question", json!({"action":"ask","text":"Confirm the scope","choices":[],"allow_multiple":false,"allow_text":true})).await;
    drop(socket);
    let waiting = tokio::time::timeout(BOUND, async {
        loop {
            let snapshot = backend
                .snapshot(session.clone(), conversation_id.clone())
                .await
                .unwrap();
            if !snapshot.pending_questions.is_empty() {
                break snapshot;
            }
            updates.next().await.unwrap();
        }
    })
    .await
    .unwrap();
    let assignment = waiting.active_assignment_id.clone().unwrap();
    let worker = WorkerId::new(format!("{}-root", assignment.as_str())).unwrap();
    let before = store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    let question = waiting.pending_questions.first().unwrap();
    let answer: Command = serde_json::from_value(json!({
        "command_id":"node-dispatch-answer","project_id":project,"expected_revision":waiting.revision,
        "action":{"type":"answer","data":{"question_id":question.question_id,"turn_id":question.turn_id,"item_id":question.item_id,"expected_revision":question.revision,"choices":[],"text":"Keep this exact scope"}}
    })).unwrap();
    backend
        .command(session.clone(), answer.clone())
        .await
        .unwrap();
    backend.command(session.clone(), answer).await.unwrap();
    let (mut socket, second) = request(&listener).await;
    assert!(
        second.to_string().contains("Keep this exact scope"),
        "same real worker receives the exact linked answer over configured HTTP"
    );
    let after = store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.body["worker_id"], after.body["worker_id"]);
    let pool =
        sqlx::PgPool::connect(&std::env::var("IRONLOOM_WORKFLOW_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
    let fence: i64 =
        sqlx::query_scalar("SELECT fence FROM ironloom.dispatch WHERE assignment_id=$1")
            .bind(assignment.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        fence, 2,
        "real Question released the first owner before Answer queued a fresh claim"
    );
    pool.close().await;
    respond(&mut socket, "node-dispatch-complete", json!({"action":"complete","summary":"Scoped root outcome; no approved plan or publication"})).await;
    drop(socket);
    tokio::time::timeout(BOUND, async {
        loop {
            if let Some(outcome) = store
                .get("role_outcome", &id(worker.as_str()))
                .await
                .unwrap()
            {
                assert_eq!(
                    outcome.body["summary"],
                    "Scoped root outcome; no approved plan or publication"
                );
                break;
            }
            updates.next().await.unwrap();
        }
    })
    .await
    .unwrap();
    // The lifecycle join preserves original ownership; it never asserts assignment completion.
    dispatch.request_stop();
    let teardown = tokio::time::timeout(BOUND, dispatch.finish())
        .await
        .unwrap();
    assert!(teardown.pending_reports.is_empty());
    teardown.result.unwrap();
    let final_snapshot = backend
        .snapshot(session.clone(), conversation_id)
        .await
        .unwrap();
    assert_eq!(
        final_snapshot.active_assignment_id.as_ref(),
        Some(&assignment)
    );
    assert!(final_snapshot.pending_questions.is_empty());
    assert!(
        tokio::time::timeout(NO_EXTRA_REQUEST, listener.accept())
            .await
            .is_err(),
        "exact Answer replay did not open another provider request"
    );
}
