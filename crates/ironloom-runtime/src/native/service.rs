//! Native protocol delegates every operation to the same application service and download owner.
use crate::{backend::FactoryBackend, source_downloads::SourceDownloads};
use ironloom_core::*;
use ironloom_service::factory::*;
use std::sync::Arc;

pub(super) struct NativeService {
    pub backend: Arc<FactoryBackend>,
    pub downloads: Arc<SourceDownloads>,
}
impl FactoryService for NativeService {
    fn projects(
        &self,
        session: AuthenticatedSession,
        query: ProjectQuery,
    ) -> BoxFuture<'_, Result<ProjectPage, ServiceError>> {
        Box::pin(async move { self.backend.projects(session, query).await })
    }
    fn create_project(
        &self,
        session: AuthenticatedSession,
        request: CreateProject,
    ) -> BoxFuture<'_, Result<ProjectSummary, ServiceError>> {
        Box::pin(async move { self.backend.clone().create_project(session, request).await })
    }
    fn self_grant_project(
        &self,
        session: AuthenticatedSession,
        project: ProjectId,
        command: CommandId,
    ) -> BoxFuture<'_, Result<ProjectSummary, ServiceError>> {
        Box::pin(async move {
            self.backend
                .self_grant_project(session, project, command)
                .await
        })
    }
    fn credentials(
        &self,
        session: AuthenticatedSession,
    ) -> BoxFuture<'_, Result<Vec<CredentialSummary>, ServiceError>> {
        Box::pin(async move { self.backend.credentials(session).await })
    }
    fn credential(
        &self,
        session: AuthenticatedSession,
        request: CredentialCommand,
    ) -> BoxFuture<'_, Result<Option<CredentialSummary>, ServiceError>> {
        Box::pin(async move { self.backend.credential(session, request).await })
    }
    fn native_connection(
        &self,
        session: AuthenticatedSession,
        node: NodeId,
    ) -> BoxFuture<'_, Result<NativeConnectionState, ServiceError>> {
        Box::pin(async move {
            {
                let state = self.backend.native_connection(session).await?;
                if state.node_id != node {
                    return Err(ServiceError::Authentication(AuthenticationError::Forbidden));
                }
                Ok(state)
            }
        })
    }
    fn configure_native(
        &self,
        session: AuthenticatedSession,
        request: NativeConnectionCommand,
    ) -> BoxFuture<'_, Result<NativeConnectionState, ServiceError>> {
        Box::pin(async move { self.backend.configure_native(session, request).await })
    }
    fn inventory(
        &self,
        session: AuthenticatedSession,
        query: ModelInventoryQuery,
    ) -> BoxFuture<'_, Result<ModelInventoryPage, ServiceError>> {
        Box::pin(async move { self.backend.inventory(session, query).await })
    }
    fn model_files(
        &self,
        session: AuthenticatedSession,
        query: ModelFilesQuery,
    ) -> BoxFuture<'_, Result<ModelFilesPage, ServiceError>> {
        Box::pin(async move { self.backend.model_files(session, query).await })
    }
    fn assess_model(
        &self,
        session: AuthenticatedSession,
        query: ModelAssessmentQuery,
    ) -> BoxFuture<'_, Result<Vec<EngineAssessment>, ServiceError>> {
        Box::pin(async move { self.backend.assess_model(session, query).await })
    }
    fn source_search(
        &self,
        session: AuthenticatedSession,
        project: Option<ProjectId>,
        query: ironloom_models::factory::SourceQuery,
    ) -> BoxFuture<'_, Result<ironloom_models::factory::SourcePage, ServiceError>> {
        Box::pin(async move { self.backend.source_search(session, project, query).await })
    }
    fn download_status(
        &self,
        session: AuthenticatedSession,
        download: ActorId,
    ) -> BoxFuture<'_, Result<ironloom_models::factory::DownloadProgress, ServiceError>> {
        Box::pin(async move { self.backend.download_status(session, download).await })
    }
    fn download(
        &self,
        session: AuthenticatedSession,
        request: DownloadCommand,
    ) -> BoxFuture<'_, Result<ironloom_models::factory::DownloadProgress, ServiceError>> {
        Box::pin(async move { self.downloads.download(session, request).await })
    }
    fn create_conversation(
        &self,
        session: AuthenticatedSession,
        request: CreateConversation,
    ) -> BoxFuture<'_, Result<ConversationSnapshot, ServiceError>> {
        Box::pin(async move { self.backend.create_conversation(session, request).await })
    }
    fn instructions(
        &self,
        session: AuthenticatedSession,
        query: InstructionQuery,
    ) -> BoxFuture<'_, Result<InstructionPage, ServiceError>> {
        Box::pin(async move { self.backend.instructions(session, query).await })
    }
    fn instruction_copies(
        &self,
        session: AuthenticatedSession,
        assignment: AssignmentId,
    ) -> BoxFuture<'_, Result<Vec<ironloom_process_graph::factory::InstructionCopy>, ServiceError>>
    {
        Box::pin(async move { self.backend.instruction_copies(session, assignment).await })
    }
    fn instruction(
        &self,
        session: AuthenticatedSession,
        request: InstructionCommand,
    ) -> BoxFuture<'_, Result<InstructionTemplate, ServiceError>> {
        Box::pin(async move { self.backend.instruction(session, request).await })
    }
    fn configuration(
        &self,
        session: AuthenticatedSession,
        project: Option<ProjectId>,
    ) -> BoxFuture<'_, Result<ConfigurationSnapshot, ServiceError>> {
        Box::pin(async move { self.backend.configuration(session, project).await })
    }
    fn configure(
        &self,
        session: AuthenticatedSession,
        request: ConfigurationCommand,
    ) -> BoxFuture<'_, Result<ConfigurationSnapshot, ServiceError>> {
        Box::pin(async move { self.backend.configure(session, request).await })
    }
    fn lessons(
        &self,
        session: AuthenticatedSession,
        query: LessonQuery,
    ) -> BoxFuture<'_, Result<LessonPage, ServiceError>> {
        Box::pin(async move { self.backend.lessons(session, query).await })
    }
    fn snapshot(
        &self,
        session: AuthenticatedSession,
        conversation: ConversationId,
    ) -> BoxFuture<'_, Result<ConversationSnapshot, ServiceError>> {
        Box::pin(async move { self.backend.snapshot(session, conversation).await })
    }
    fn history(
        &self,
        session: AuthenticatedSession,
        query: HistoryQuery,
    ) -> BoxFuture<'_, Result<HistoryPage, ServiceError>> {
        Box::pin(async move { self.backend.history(session, query).await })
    }
    fn subscribe(
        &self,
        session: AuthenticatedSession,
        after: ReplayCursor,
    ) -> BoxFuture<'_, Result<EventSubscription, ServiceError>> {
        Box::pin(async move { self.backend.subscribe(session, after).await })
    }
    fn command(
        &self,
        session: AuthenticatedSession,
        command: Command,
    ) -> BoxFuture<'_, Result<CommandReceipt, ServiceError>> {
        Box::pin(async move { self.backend.command(session, command).await })
    }
    fn replay(
        &self,
        session: AuthenticatedSession,
        cursor: ReplayCursor,
    ) -> BoxFuture<'_, Result<Vec<ServiceEvent>, ServiceError>> {
        Box::pin(async move { self.backend.replay(session, cursor).await })
    }
    fn sessions(
        &self,
        session: AuthenticatedSession,
        query: SessionQuery,
    ) -> BoxFuture<'_, Result<Vec<SessionSummary>, ServiceError>> {
        Box::pin(async move { self.backend.sessions(session, query).await })
    }
}
