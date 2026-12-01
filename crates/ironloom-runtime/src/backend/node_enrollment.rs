//! Administrator enrollment binds provisioned identities to this configured service node.
use super::*;
use ironloom_storage::factory::{NodeEnrollment, NodeEnrollmentData};

impl FactoryBackend {
    /// Enrolls this service's configured node after current installation EnrollNode authorization.
    /// Provisioned references remain metadata; this does not manufacture or attest key possession.
    pub async fn enroll_node(
        &self,
        session: AuthenticatedSession,
        request: EnrollNode,
    ) -> Result<NodeEnrollment, ServiceError> {
        self.authenticated(&session).await?;
        if request.node_id != self.infrastructure.node_id {
            return Err(forbidden());
        }
        let resource = self.resource(None).await?;
        self.require(
            &session.operator_id,
            resource.clone(),
            Permission::EnrollNode,
        )
        .await?;
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &request.command_id,
                &value(&request)?,
                &actor(&format!("node:{}", request.node_id.as_str()))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(outcome) => return read(outcome),
            Operation::Write(batch) => batch,
        };
        let enrollment = NodeEnrollment::new(NodeEnrollmentData {
            installation_id: InstallationId::new(self.installation.as_str())
                .map_err(|_| ServiceError::Unavailable)?,
            node_id: request.node_id.clone(),
            host_id: request.host_id.clone(),
            approved_by: session.operator_id.clone(),
            public_key: request.public_key.clone(),
            key_access_ref: request.key_access_ref.clone(),
            protocol_revision: request.protocol_revision,
        })
        .map_err(ServiceError::Validation)?;
        batch.enroll_node(&enrollment).await.map_err(database)?;
        batch
            .audit(
                None,
                "node.enrolled",
                &serde_json::json!({"node":request.node_id,"host":request.host_id}),
            )
            .await
            .map_err(database)?;
        batch
            .append_changes(&[ChangeInput {
                scope: ChangeScope::Node(request.node_id.clone()),
                change: Change::StateChanged {},
            }])
            .await
            .map_err(database)?;
        self.require(&session.operator_id, resource, Permission::EnrollNode)
            .await?;
        if !batch
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        batch.commit(&value(&enrollment)?).await.map_err(database)?;
        Ok(enrollment)
    }
}
