//! Authenticated shared-service HTTP transport; this module makes no dispatch decisions.
use super::auth::{AuthTransport, HttpError, body};
use crate::backend::FactoryBackend;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, header},
    middleware,
    routing::{get, post},
};
use ironloom_core::*;
use ironloom_service::factory::*;
use serde::Deserialize;
use std::sync::Arc;

const MAX_COMMAND_BODY: usize = 1024 * 1024;
/// Runtime-selected backend and shared opaque-session transport, common to all service routes.
#[derive(Clone)]
pub struct FactoryTransport {
    backend: Arc<FactoryBackend>,
    auth: AuthTransport,
    downloads: Option<Arc<crate::source_downloads::SourceDownloads>>,
    catalogs: Arc<dyn crate::source_downloads::SourceCatalogs>,
}
impl FactoryTransport {
    /// Binds existing service state and authentication without creating an alternate identity store.
    pub fn new(backend: Arc<FactoryBackend>, auth: AuthTransport) -> Self {
        Self {
            backend,
            auth,
            downloads: None,
            catalogs: Arc::new(crate::source_downloads::OfficialSourceCatalogs),
        }
    }
    /// Binds trusted metadata adapters without enabling download or execution operations.
    pub fn with_sources(
        mut self,
        catalogs: Arc<dyn crate::source_downloads::SourceCatalogs>,
    ) -> Self {
        self.catalogs = catalogs;
        self
    }
    /// Binds the service-owned original download adapters; the transport makes no admission decisions.
    pub fn with_downloads(
        mut self,
        downloads: Arc<crate::source_downloads::SourceDownloads>,
    ) -> Self {
        self.catalogs = downloads.catalogs();
        self.downloads = Some(downloads);
        self
    }
}
/// Builds currently implemented routes relative to the configured deployment base.
pub fn router(state: FactoryTransport) -> Router {
    Router::new()
        .route("/api/v1/projects", get(projects).post(create_project))
        .route("/api/v1/nodes", post(enroll_node))
        .route(
            "/api/v1/projects/{project}/self-grant",
            axum::routing::post(self_grant_project),
        )
        .route("/api/v1/models/files", get(model_files))
        .route("/api/v1/models/inventory", get(model_inventory))
        .route("/api/v1/models/assessments", post(model_assessment))
        .route("/api/v1/models/search", axum::routing::post(source_search))
        .route("/api/v1/models/downloads", axum::routing::post(download))
        .route("/api/v1/models/downloads/{id}", get(download_status))
        .route("/api/v1/models/downloads/{id}/events", get(download_events))
        .route("/api/v1/credentials", get(credentials).post(credential))
        .route("/api/v1/native/connections/{node}", get(native_connection))
        .route("/api/v1/native/connections", post(configure_native))
        .route("/api/v1/configuration", get(configuration).post(configure))
        .route("/api/v1/instructions", get(instructions).post(instruction))
        .route(
            "/api/v1/assignments/{id}/instructions",
            get(instruction_copies),
        )
        .route(
            "/api/v1/assignments/{id}/instructions/events",
            get(instruction_copy_events),
        )
        .route("/api/v1/sessions", get(sessions).post(create_conversation))
        .route("/api/v1/sessions/{id}/snapshot", get(snapshot))
        .route("/api/v1/sessions/{id}/history", get(history))
        .route("/api/v1/events", get(events))
        .route(COMMANDS_PATH, axum::routing::post(command))
        .route("/api/v1/projects/{project}/lessons", get(lessons))
        .layer(DefaultBodyLimit::max(MAX_COMMAND_BODY))
        .layer(middleware::map_response(
            |mut response: axum::response::Response| async move {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                response
            },
        ))
        .layer(middleware::from_fn(super::telemetry::observe))
        .with_state(state)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceParameters {
    project_id: Option<ProjectId>,
}
async fn source_search(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(parameters): Query<SourceParameters>,
    bytes: Bytes,
) -> Result<Json<ironloom_models::factory::SourcePage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let query = body(&headers, &bytes)?;
    state
        .backend
        .source_search_with(
            session,
            parameters.project_id,
            query,
            state.catalogs.as_ref(),
        )
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn download(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<ironloom_models::factory::DownloadProgress>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let request = body(&headers, &bytes)?;
    state
        .downloads
        .ok_or(HttpError(ServiceError::Unavailable))?
        .download(session, request)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn download_status(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(id): Path<ActorId>,
) -> Result<Json<ironloom_models::factory::DownloadProgress>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .download_status(session, id)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn enroll_node(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<ironloom_storage::factory::NodeEnrollment>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .enroll_node(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn native_connection(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(node): Path<NodeId>,
) -> Result<Json<NativeConnectionState>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let current = state
        .backend
        .native_connection(session)
        .await
        .map_err(HttpError)?;
    if current.node_id != node {
        return Err(HttpError(ServiceError::Authentication(
            AuthenticationError::Forbidden,
        )));
    }
    Ok(Json(current))
}
async fn configure_native(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<NativeConnectionState>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .configure_native(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn credentials(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
) -> Result<Json<Vec<CredentialSummary>>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .credentials(session)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn credential(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Option<CredentialSummary>>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let request: CredentialCommand = body(&headers, &bytes)?;
    state
        .backend
        .credential(session, request)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectParameters {
    after: Option<ActorId>,
    limit: Counter,
}
async fn projects(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<ProjectParameters>,
) -> Result<Json<ProjectPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let query = ProjectQuery::new(ProjectQueryData {
        after: query.after,
        limit: query.limit,
    })
    .map_err(|error| HttpError(ServiceError::Validation(error)))?;
    state
        .backend
        .projects(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn create_project(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<ProjectSummary>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .create_project(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(transparent)]
struct ProjectGrantCommand(CommandId);
impl ironloom_core::validation::Validate for ProjectGrantCommand {
    fn validate(&self) -> Result<(), ironloom_core::validation::ValidationErrors> {
        Ok(())
    }
}
async fn self_grant_project(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(project): Path<ProjectId>,
    bytes: Bytes,
) -> Result<Json<ProjectSummary>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let command: ironloom_core::validation::Validated<ProjectGrantCommand> =
        body(&headers, &bytes)?;
    state
        .backend
        .self_grant_project(session, project, command.0.clone())
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn instruction_copies(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(assignment): Path<AssignmentId>,
) -> Result<Json<Vec<ironloom_process_graph::factory::InstructionCopy>>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .instruction_copies(session, assignment)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn command(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<CommandReceipt>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let request: Command = body(&headers, &bytes)?;
    state
        .backend
        .command(session, request)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LessonParameters {
    assignment_id: Option<AssignmentId>,
    scope: Option<ironloom_storage::factory::RecordScope>,
    after: Option<LessonId>,
    limit: Counter,
}
async fn lessons(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(project): Path<ProjectId>,
    Query(query): Query<LessonParameters>,
) -> Result<Json<LessonPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let query = LessonQuery::new(LessonQueryData {
        project_id: project,
        assignment_id: query.assignment_id,
        scope: query.scope,
        after: query.after,
        limit: query.limit,
    })
    .map_err(|error| HttpError(ServiceError::Validation(error)))?;
    state
        .backend
        .lessons(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    conversation_id: ConversationId,
}
async fn events(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Result<
    axum::response::Sse<
        impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    HttpError,
> {
    use futures_util::StreamExt;
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let header = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            HttpError(ServiceError::Validation(
                ironloom_core::validation::ValidationErrors::field("cursor", "required"),
            ))
        })?;
    let after = decode_cursor(header).map_err(HttpError)?;
    if after.conversation_id != query.conversation_id {
        return Err(HttpError(ServiceError::Validation(
            ironloom_core::validation::ValidationErrors::field(
                "cursor.conversation_id",
                "conversation_mismatch",
            ),
        )));
    }
    let subscription = state
        .backend
        .subscribe(session, after)
        .await
        .map_err(HttpError)?;
    let stream = tokio_stream::wrappers::ReceiverStream::new(subscription.events).map(|result| {
        let event = result
            .and_then(|event| super::sse_event(&event))
            .unwrap_or_else(|error| {
                axum::response::sse::Event::default()
                    .event("ironloom.error")
                    .json_data(error)
                    .expect("redacted service error serializes")
            });
        Ok(event)
    });
    Ok(axum::response::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}
async fn sessions(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Vec<SessionSummary>>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .sessions(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeQuery {
    project_id: Option<ProjectId>,
}
async fn configuration(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<ConfigurationSnapshot>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .configuration(session, query.project_id)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn configure(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<ConfigurationSnapshot>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .configure(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn instructions(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<InstructionQuery>,
) -> Result<Json<InstructionPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .instructions(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn instruction(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<InstructionTemplate>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .instruction(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn create_conversation(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<ConversationSnapshot>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .create_conversation(session, body(&headers, &bytes)?)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn snapshot(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(conversation): Path<ConversationId>,
) -> Result<Json<ConversationSnapshot>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    state
        .backend
        .snapshot(session, conversation)
        .await
        .map(Json)
        .map_err(HttpError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryParameters {
    as_of: String,
    direction: HistoryDirection,
    before: Option<ItemId>,
    after: Option<ItemId>,
    turn_id: Option<TurnId>,
    limit: Counter,
}
async fn history(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(conversation): Path<ConversationId>,
    Query(query): Query<HistoryParameters>,
) -> Result<Json<HistoryPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let as_of = decode_cursor(&query.as_of).map_err(HttpError)?;
    if as_of.conversation_id != conversation {
        return Err(HttpError(ServiceError::Validation(
            ironloom_core::validation::ValidationErrors::field(
                "as_of.conversation_id",
                "conversation_mismatch",
            ),
        )));
    }
    let query = HistoryQuery::new(HistoryQueryData {
        as_of,
        direction: query.direction,
        before: query.before,
        after: query.after,
        turn_id: query.turn_id,
        limit: query.limit,
    })
    .map_err(|error| HttpError(ServiceError::Validation(error)))?;
    state
        .backend
        .history(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryParameters {
    project_id: Option<ProjectId>,
    after: Option<ActorId>,
    limit: Counter,
    publisher: Option<ActorId>,
    host: Option<ActorId>,
    verification: Option<ModelVerification>,
}
async fn model_inventory(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<InventoryParameters>,
) -> Result<Json<ModelInventoryPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let query = ModelInventoryQuery::new(ModelInventoryQueryData {
        project_id: query.project_id,
        after: query.after,
        limit: query.limit,
        publisher: query.publisher,
        host: query.host,
        verification: query.verification,
    })
    .map_err(|error| HttpError(ServiceError::Validation(error)))?;
    state
        .backend
        .inventory(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}
async fn model_assessment(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Vec<EngineAssessment>>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, true)
        .await
        .map_err(HttpError)?;
    let query = body(&headers, &bytes)?;
    state
        .backend
        .assess_model_with(session, query, state.catalogs.as_ref())
        .await
        .map(Json)
        .map_err(HttpError)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelFilesParameters {
    project_id: Option<ProjectId>,
    inventory_id: Option<ActorId>,
    host: Option<ActorId>,
    repository_id: Option<ActorId>,
    revision: Option<ActorId>,
    after: Option<ActorId>,
    limit: Counter,
}
async fn model_files(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Query(query): Query<ModelFilesParameters>,
) -> Result<Json<ModelFilesPage>, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let query = ModelFilesQuery::new(ModelFilesQueryData {
        project_id: query.project_id,
        inventory_id: query.inventory_id,
        host: query.host,
        repository_id: query.repository_id,
        revision: query.revision,
        after: query.after,
        limit: query.limit,
    })
    .map_err(|error| HttpError(ServiceError::Validation(error)))?;
    state
        .backend
        .model_files(session, query)
        .await
        .map(Json)
        .map_err(HttpError)
}

fn projection_after(headers: &HeaderMap) -> Result<Option<Counter>, HttpError> {
    headers
        .get("last-event-id")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .map(Counter::new)
                .ok_or_else(|| {
                    HttpError(ServiceError::Validation(
                        ironloom_core::validation::ValidationErrors::field(
                            "watermark",
                            "invalid_counter",
                        ),
                    ))
                })
        })
        .transpose()
}
fn projection_response(
    subscription: crate::backend::StateProjectionSubscription,
    name: &'static str,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use futures_util::StreamExt;
    let stream =
        tokio_stream::wrappers::ReceiverStream::new(subscription.updates).map(move |result| {
            let event = match result {
                Ok(projection) => axum::response::sse::Event::default()
                    .event(name)
                    .id(projection.watermark().get().to_string())
                    .json_data(projection)
                    .expect("validated typed projection serializes"),
                Err(error) => axum::response::sse::Event::default()
                    .event("ironloom.error")
                    .json_data(error)
                    .expect("redacted service error serializes"),
            };
            Ok::<_, std::convert::Infallible>(event)
        });
    axum::response::Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}
async fn download_events(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Result<axum::response::Response, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let id = ActorId::new(raw).map_err(|_| {
        HttpError(ServiceError::Validation(
            ironloom_core::validation::ValidationErrors::field("download_id", "invalid_identity"),
        ))
    })?;
    let subscription = state
        .backend
        .subscribe_download_progress(session, id, projection_after(&headers)?)
        .await
        .map_err(HttpError)?;
    Ok(projection_response(subscription, "ironloom.download"))
}
async fn instruction_copy_events(
    State(state): State<FactoryTransport>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Result<axum::response::Response, HttpError> {
    let session = state
        .auth
        .authenticate(&headers, false)
        .await
        .map_err(HttpError)?;
    let id = AssignmentId::new(raw).map_err(|_| {
        HttpError(ServiceError::Validation(
            ironloom_core::validation::ValidationErrors::field("assignment_id", "invalid_identity"),
        ))
    })?;
    let subscription = state
        .backend
        .subscribe_instruction_copies(session, id, projection_after(&headers)?)
        .await
        .map_err(HttpError)?;
    Ok(projection_response(subscription, "ironloom.instructions"))
}
