//! Native runtime callbacks bind transport presentation to shared durable service authority.
use crate::backend::FactoryBackend;
use ironloom_core::{ActorId, ConversationId};
use ironloom_native::relay::RelayError;
use ironloom_service::factory::{AuthenticatedSession, NativeEnrollment, ServiceError};
use ironloom_storage::postgres::{DatabaseError, Store, native::NativeTransaction};
use std::{path::PathBuf, sync::Arc};

mod authority;
mod projection;
mod registration;
mod service;
mod stores;
mod transport;

const TRANSPORT_KIND: &str = "native_transport";

/// One generation-bound native callback set, using the existing mapped human service session.
/// Construction performs no network enrollment, account refresh, device probe or execution.
pub struct NativeRuntime {
    store: Store,
    backend: Arc<FactoryBackend>,
    enrollment: NativeEnrollment,
    session: AuthenticatedSession,
    home: PathBuf,
    projects_root: PathBuf,
}
impl NativeRuntime {
    /// Binds trusted composition inputs. The current persisted mapping is revalidated on every use;
    /// neither an upstream peer nor this captured enrollment grants project or execution authority.
    pub fn new(
        store: Store,
        backend: Arc<FactoryBackend>,
        enrollment: NativeEnrollment,
        session: AuthenticatedSession,
        home: PathBuf,
        projects_root: PathBuf,
    ) -> Result<Self, ServiceError> {
        if enrollment.operator_id != session.operator_id
            || !enrollment.enabled
            || !home.is_absolute()
            || !projects_root.is_absolute()
        {
            return Err(ServiceError::Authentication(
                ironloom_service::factory::AuthenticationError::Forbidden,
            ));
        }
        Ok(Self {
            store,
            backend,
            enrollment,
            session,
            home,
            projects_root,
        })
    }
    /// Constructs the native socket over the same service backend and durable viewer/outbox ports.
    /// This remains inert: enrollment and socket connection belong to the retained service task.
    pub fn socket(
        self: Arc<Self>,
        downloads: Arc<crate::source_downloads::SourceDownloads>,
        name: String,
    ) -> Result<ironloom_native::socket::NativeSocket, RelayError> {
        let service = Arc::new(service::NativeService {
            backend: self.backend.clone(),
            downloads,
        });
        let wakeup = Arc::new(tokio::sync::Notify::new());
        let views = Arc::new(ironloom_native::views::NativeViews::new(
            service.clone(),
            self.clone(),
            self.clone(),
            wakeup.clone(),
        ));
        let rpc = Arc::new(ironloom_native::rpc::NativeRpc::new(
            service,
            self.clone(),
            views,
        ));
        ironloom_native::socket::NativeSocket::new(
            self.clone(),
            self.backend.clone(),
            rpc,
            name,
            wakeup,
        )
    }
    async fn transaction(&self) -> Result<NativeTransaction, RelayError> {
        let mut tx = self
            .store
            .native_state(&self.session.operator_id, &self.enrollment.node_id)
            .await
            .map_err(database)?;
        self.backend
            .validate_native(&mut tx, &self.enrollment, &self.session)
            .await
            .map_err(service_error)?;
        Ok(tx)
    }
    fn key(&self) -> Result<ActorId, RelayError> {
        ActorId::new(format!(
            "{}:{}:{}",
            self.enrollment.node_id.as_str(),
            self.session.operator_id.as_str(),
            self.enrollment.authentication_generation.get()
        ))
        .map_err(|_| RelayError::Unavailable)
    }
    async fn state(
        &self,
        tx: &mut NativeTransaction,
    ) -> Result<(Option<u64>, transport::Transport), RelayError> {
        match tx
            .get(TRANSPORT_KIND, &self.key()?)
            .await
            .map_err(database)?
        {
            None => Ok((None, transport::Transport::default())),
            Some(record) if record.project.is_none() && record.assignment.is_none() => {
                let state =
                    serde_json::from_value(record.body).map_err(|_| RelayError::Unavailable)?;
                Ok((Some(record.revision), state))
            }
            Some(_) => Err(RelayError::Unavailable),
        }
    }
    async fn save(
        &self,
        mut tx: NativeTransaction,
        revision: Option<u64>,
        state: &transport::Transport,
    ) -> Result<(), RelayError> {
        tx.put(
            TRANSPORT_KIND,
            &self.key()?,
            revision,
            &serde_json::to_value(state).map_err(|_| RelayError::Unavailable)?,
        )
        .await
        .map_err(database)?;
        tx.commit().await.map_err(database)
    }
    async fn authorize(&self, conversations: &[ConversationId]) -> Result<(), RelayError> {
        for conversation in conversations {
            self.backend
                .snapshot(self.session.clone(), conversation.clone())
                .await
                .map_err(service_error)?;
        }
        Ok(())
    }
}
fn database(_: DatabaseError) -> RelayError {
    RelayError::Unavailable
}
fn service_error(error: ServiceError) -> RelayError {
    match error {
        ServiceError::Authentication(_) => RelayError::Authentication,
        ServiceError::ApprovalRequired => RelayError::ApprovalRequired,
        _ => RelayError::Unavailable,
    }
}
