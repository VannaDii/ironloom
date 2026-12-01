//! Authorized project catalog. Filesystem loss does not remove metadata or create replacement roots.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ironloom_policy::live::Relationship;
use ironloom_storage::postgres::projects::ProjectMetadata;
use ironloom_storage::postgres::{
    changes::{Change, ChangeInput, ChangeScope},
    project_native::ProjectNativeIdentity,
};
use std::time::Duration;

const PROJECT_NATIVE_LEASE: Duration = Duration::from_secs(60);
const PROJECT_NATIVE_RENEW_INTERVAL: Duration = Duration::from_secs(10);

pub(super) const ACCESS_KIND: &str = "project_access";
const CREATION_KIND: &str = "project_creation";
const PROJECT_PERMISSIONS: [Permission; 4] = [
    Permission::Operate,
    Permission::Approve,
    Permission::Manage,
    Permission::SelfGrant,
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectAccess {
    project: ProjectId,
    owner: OperatorId,
    viewers: BTreeSet<OperatorId>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectGrantIntent {
    resource_kind: String,
    resource_id: ProjectId,
    delta: ProjectGrantDelta,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ProjectGrantDelta {
    OwnerInit {
        installation: ActorId,
        owner: OperatorId,
    },
    SelfGrantViewer {
        operator: OperatorId,
        command: CommandId,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectCreation {
    project: ProjectId,
    owner: OperatorId,
    node: NodeId,
    request: CreateProject,
    native: ironloom_worktrees::projects::ProjectRepository,
    source_credential_revision: Option<Counter>,
    git_identity_revision: Counter,
}

impl ProjectCreation {
    fn native_identity(&self) -> ProjectNativeIdentity {
        ProjectNativeIdentity {
            project: self.project.clone(),
            command: self.request.command_id.clone(),
            operation: self.native.operation().clone(),
            node: self.node.clone(),
        }
    }
    fn change(&self) -> ChangeInput {
        ChangeInput {
            scope: ChangeScope::Project(self.project.clone()),
            change: Change::StateChanged {},
        }
    }
}

fn access(record: Record, metadata: &ProjectMetadata) -> Result<ProjectAccess, ServiceError> {
    let state: ProjectAccess =
        serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
    if record.project.as_ref() != Some(&metadata.project)
        || record.assignment.is_some()
        || state.project != metadata.project
        || state.owner != metadata.owner
    {
        return Err(ServiceError::Unavailable);
    }
    Ok(state)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectCursor {
    time: Counter,
    project: ProjectId,
}
fn cursor(row: &ProjectMetadata) -> Result<ActorId, ServiceError> {
    actor(
        &URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&ProjectCursor {
                time: Counter::new(row.interacted_ms),
                project: row.project.clone(),
            })
            .map_err(|_| ServiceError::Unavailable)?,
        ),
    )
}
fn decode_after(value: Option<&ActorId>) -> Result<Option<ProjectCursor>, ServiceError> {
    value
        .map(|value| {
            if value.as_str().len() > MAX_CURSOR_LENGTH {
                return Err(ServiceError::Conflict);
            }
            serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(value.as_str())
                    .map_err(|_| ServiceError::Conflict)?,
            )
            .map_err(|_| ServiceError::Conflict)
        })
        .transpose()
}
impl FactoryBackend {
    /// Lists currently viewable projects even if their node/mount/Git repository is unavailable.
    /// Permission vectors describe present grants and never authorize a later operation.
    pub async fn projects(
        &self,
        session: AuthenticatedSession,
        query: ProjectQuery,
    ) -> Result<ProjectPage, ServiceError> {
        self.authenticated(&session).await?;
        let mut after = decode_after(query.after.as_ref())?;
        if let Some(after) = &after {
            self.require(
                &session.operator_id,
                self.resource(Some(&after.project)).await?,
                Permission::View,
            )
            .await?;
        }
        let mut found = Vec::new();
        loop {
            let rows = self
                .store
                .project_page(
                    after
                        .as_ref()
                        .map(|after| (after.time.get(), &after.project)),
                    MAX_SESSION_PAGE as u32,
                )
                .await
                .map_err(database)?;
            let exhausted = rows.len() < MAX_SESSION_PAGE as usize;
            for row in rows {
                after = Some(ProjectCursor {
                    time: Counter::new(row.interacted_ms),
                    project: row.project.clone(),
                });
                let resource = self.resource(Some(&row.project)).await?;
                match self
                    .require(&session.operator_id, resource.clone(), Permission::View)
                    .await
                {
                    Ok(()) => {}
                    Err(ServiceError::Authentication(AuthenticationError::Forbidden)) => continue,
                    Err(error) => return Err(error),
                }
                if found.len() == query.limit.get() as usize {
                    let last: &(ProjectMetadata, ProjectSummary) =
                        found.last().ok_or(ServiceError::Unavailable)?;
                    let next_after = Some(cursor(&last.0)?);
                    return ProjectPage::new(ProjectPageData {
                        projects: found.into_iter().map(|(_, summary)| summary).collect(),
                        next_after,
                    })
                    .map_err(ServiceError::Validation);
                }
                let mut permissions = vec![Permission::View];
                for permission in PROJECT_PERMISSIONS {
                    match self
                        .require(&session.operator_id, resource.clone(), permission.clone())
                        .await
                    {
                        Ok(()) => permissions.push(permission),
                        Err(
                            ServiceError::Authentication(AuthenticationError::Forbidden)
                            | ServiceError::ApprovalRequired,
                        ) => {}
                        Err(error) => return Err(error),
                    }
                }
                let node = row.node.clone().ok_or(ServiceError::Unavailable)?;
                let storage = if node == self.infrastructure.node_id
                    && project_directory_available(&self.infrastructure.projects_root, &row.project)
                        .await
                {
                    ProjectStorageState::Available
                } else {
                    ProjectStorageState::Unavailable
                };
                let summary = ProjectSummary::new(ProjectSummaryData {
                    project_id: row.project.clone(),
                    name: row.name.clone(),
                    owner: row.owner.clone(),
                    owner_node: node,
                    storage,
                    last_human_interaction_ms: Counter::new(row.interacted_ms),
                    permissions,
                })
                .map_err(ServiceError::Validation)?;
                found.push((row, summary));
            }
            if exhausted {
                return ProjectPage::new(ProjectPageData {
                    projects: found.into_iter().map(|(_, summary)| summary).collect(),
                    next_after: None,
                })
                .map_err(ServiceError::Validation);
            }
        }
    }
}
async fn project_directory_available(root: &std::path::Path, project: &ProjectId) -> bool {
    // Only service-assigned single-component IDs identify managed directories. Missing roots and
    // symlinks are unavailable; discovering them never creates a fresh project/workspace.
    if !ironloom_worktrees::files::ordinary_path(project.as_str()) || project.as_str().contains('/')
    {
        return false;
    }
    for path in [
        root.to_owned(),
        root.join(project.as_str()),
        root.join(project.as_str()).join("repository"),
        root.join(project.as_str()).join("repository/.git"),
    ] {
        if !tokio::fs::symlink_metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.is_symlink())
        {
            return false;
        }
    }
    let mut command = tokio::process::Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("--no-optional-locks")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(root.join(project.as_str()).join("repository"))
        .args(["rev-parse", "--git-dir"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(2), command.status())
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

impl FactoryBackend {
    /// Creates one creator-owned local repository through the existing durable command identity.
    /// Caller loss does not abandon the original native operation. Positively NeverStarted replay
    /// may initialize; Started/Observed replay only observes and never replaces missing or partial
    /// state. Empty origins receive one baseline attributed to the captured configured operator.
    pub async fn create_project(
        self: Arc<Self>,
        session: AuthenticatedSession,
        request: CreateProject,
    ) -> Result<ProjectSummary, ServiceError> {
        tokio::spawn(async move { self.create_project_owned(session, request).await })
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }

    async fn create_project_owned(
        &self,
        session: AuthenticatedSession,
        request: CreateProject,
    ) -> Result<ProjectSummary, ServiceError> {
        self.authenticated(&session).await?;
        self.require(
            &session.operator_id,
            self.resource(None).await?,
            Permission::Operate,
        )
        .await?;
        if request.repository.is_none() && request.source_credential_id.is_some() {
            return Err(ServiceError::Unavailable);
        }
        let project = ProjectId::new(format!("project-{}", uuid::Uuid::new_v4().simple()))
            .map_err(|_| ServiceError::Unavailable)?;
        let key = actor(project.as_str())?;
        let payload = serde_json::json!({"operation":"create_project","request":request});
        let original = match self
            .store
            .begin(
                &session.operator_id,
                &request.command_id,
                &payload,
                &actor(&format!("{ACCESS_KIND}:{}", project.as_str()))?,
            )
            .await
            .map_err(database)?
        {
            Operation::Replay(receipt) => {
                let project: ProjectId = serde_json::from_value(
                    receipt
                        .get("project_id")
                        .cloned()
                        .ok_or(ServiceError::Unavailable)?,
                )
                .map_err(|_| ServiceError::Unavailable)?;
                let saved = self
                    .store
                    .get(CREATION_KIND, &actor(project.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?;
                let original: ProjectCreation =
                    serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
                if saved.project.as_ref() != Some(&project)
                    || saved.assignment.is_some()
                    || original.project != project
                    || original.owner != session.operator_id
                    || original.request != request
                    || receipt.get("grant_intent").and_then(Value::as_str)
                        != Some(format!("project-owner:{}", project.as_str()).as_str())
                {
                    return Err(ServiceError::Conflict);
                }
                original
            }
            Operation::Write(mut batch) => {
                if batch
                    .node_enrollment(&self.infrastructure.node_id)
                    .await
                    .map_err(database)?
                    .is_none_or(|node| node.installation_id.as_str() != self.installation.as_str())
                {
                    return Err(ServiceError::Unavailable);
                }
                let (git_identity, git_identity_revision) =
                    self.project_git_identity(&mut batch).await?;
                let operation =
                    actor(&format!("project-create-{}", uuid::Uuid::new_v4().simple()))?;
                let (native, source_credential_revision) = if let Some(repository) =
                    &request.repository
                {
                    let (revision, token) = if let Some(credential) = &request.source_credential_id
                    {
                        let (revision, secret) = self
                            .credential_material(&session.operator_id, credential)
                            .await?;
                        (
                            Some(revision),
                            Some(String::from_utf8(secret).map_err(|_| ServiceError::Unavailable)?),
                        )
                    } else {
                        (None, None)
                    };
                    let transport = self.project_github.clone();
                    let repository = repository.clone();
                    let source = tokio::task::spawn_blocking(move || {
                        let transport = transport.unwrap_or_else(|| {
                            Arc::new(ironloom_github::GitHubHttpTransport::public_api())
                        });
                        let client = if let Some(token) = token {
                            ironloom_github::GitHubApiClient::new(token, transport)
                        } else {
                            ironloom_github::GitHubApiClient::anonymous(transport)
                        };
                        client.read_import_source(&repository)
                    })
                    .await
                    .map_err(|_| ServiceError::Unavailable)?
                    .map_err(|_| ServiceError::Unavailable)?;
                    let native = ironloom_worktrees::projects::ProjectRepository::prepare_import(
                        &self.infrastructure.projects_root,
                        project.clone(),
                        operation,
                        ironloom_worktrees::projects::ProjectSource {
                            repository: source.repository,
                            branch: source.branch,
                            commit: source.commit,
                        },
                        git_identity,
                    )
                    .await
                    .map_err(|_| ServiceError::Unavailable)?;
                    (native, revision)
                } else {
                    (
                        ironloom_worktrees::projects::ProjectRepository::prepare(
                            &self.infrastructure.projects_root,
                            project.clone(),
                            operation,
                            git_identity,
                        )
                        .await
                        .map_err(|_| ServiceError::Unavailable)?,
                        None,
                    )
                };
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(forbidden());
                }
                self.require(
                    &session.operator_id,
                    self.resource(None).await?,
                    Permission::Operate,
                )
                .await?;
                let original = ProjectCreation {
                    project: project.clone(),
                    owner: session.operator_id.clone(),
                    node: self.infrastructure.node_id.clone(),
                    request: request.clone(),
                    native,
                    source_credential_revision,
                    git_identity_revision,
                };
                batch
                    .create_project(
                        &project,
                        &request.name,
                        Some(&actor(self.infrastructure.node_id.as_str())?),
                    )
                    .await
                    .map_err(database)?;
                batch
                    .prepare_project_native(&original.native_identity())
                    .await
                    .map_err(database)?;
                batch
                    .insert_record(
                        CREATION_KIND,
                        &key,
                        Some(&project),
                        None,
                        1,
                        &value(&original)?,
                    )
                    .await
                    .map_err(database)?;
                let state = ProjectAccess {
                    project: project.clone(),
                    owner: session.operator_id.clone(),
                    viewers: BTreeSet::new(),
                };
                batch
                    .insert_record(ACCESS_KIND, &key, Some(&project), None, 1, &value(&state)?)
                    .await
                    .map_err(database)?;
                let grant_change = batch
                    .grant_intent(
                        &actor(&format!("project-owner:{}", project.as_str()))?,
                        &value(&ProjectGrantIntent {
                            resource_kind: ACCESS_KIND.into(),
                            resource_id: project.clone(),
                            delta: ProjectGrantDelta::OwnerInit {
                                installation: self.installation.clone(),
                                owner: session.operator_id.clone(),
                            },
                        })?,
                    )
                    .await
                    .map_err(database)?;
                batch.audit(Some(&project), "project.created", &serde_json::json!({"project_id":project,"owner":session.operator_id,"node":self.infrastructure.node_id,"repository":request.repository})).await.map_err(database)?;
                batch
                    .append_changes(
                        &std::iter::once(original.change())
                            .chain(grant_change)
                            .collect::<Vec<_>>(),
                    )
                    .await
                    .map_err(database)?;
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(forbidden());
                }
                self.require(
                    &session.operator_id,
                    self.resource(None).await?,
                    Permission::Operate,
                )
                .await?;
                (*batch)
                    .commit(&serde_json::json!({"project_id":project,"grant_intent":format!("project-owner:{}",project.as_str())}))
                    .await
                    .map_err(database)?;
                original
            }
        };
        self.synchronize_project_access(
            &original.project,
            &actor(&format!("project-owner:{}", original.project.as_str()))?,
        )
        .await?;
        self.initialize_original_project(&session, &original)
            .await?;
        self.project_summary(&session, &original.project).await
    }

    async fn project_git_identity(
        &self,
        batch: &mut Batch,
    ) -> Result<(ironloom_core::git::GitIdentity, Counter), ServiceError> {
        batch.lock_configuration().await.map_err(database)?;
        let state = batch
            .get(CONFIGURATION_KIND, &configuration_key(None)?)
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, None))
            .transpose()?
            .ok_or(ServiceError::Unavailable)?;
        let revision = state
            .git_identity_revision
            .ok_or(ServiceError::Unavailable)?;
        let identity = state
            .changes
            .setup
            .as_ref()
            .ok_or(ServiceError::Unavailable)?
            .git_identity
            .clone();
        Ok((identity, revision))
    }
    async fn require_project_git_identity(
        &self,
        batch: &mut Batch,
        original: &ProjectCreation,
    ) -> Result<(), ServiceError> {
        let (identity, revision) = self.project_git_identity(batch).await?;
        if &identity != original.native.identity() || revision != original.git_identity_revision {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    async fn initialize_original_project(
        &self,
        session: &AuthenticatedSession,
        original: &ProjectCreation,
    ) -> Result<(), ServiceError> {
        if original.node != self.infrastructure.node_id
            || original.native.path()
                != self
                    .infrastructure
                    .projects_root
                    .join(original.project.as_str())
                    .join("repository")
        {
            return Err(ServiceError::Unavailable);
        }
        let identity = original.native_identity();
        let command = CommandId::new(format!("project-native-{}", original.project.as_str()))
            .map_err(|_| ServiceError::Unavailable)?;
        let initialize = match self
            .store
            .begin(
                &original.owner,
                &command,
                &value(original)?,
                &workspaces::workspace_scope(&original.project)?,
            )
            .await
            .map_err(database)?
        {
            Operation::Replay(_) => false,
            Operation::Write(mut batch) => {
                self.require_project_git_identity(&mut batch, original)
                    .await?;
                let attempt = actor(&format!(
                    "project-attempt-{}",
                    uuid::Uuid::new_v4().simple()
                ))?;
                let claim = batch
                    .start_project_native(&identity, attempt, PROJECT_NATIVE_LEASE)
                    .await
                    .map_err(database)?;
                batch
                    .append_changes(&[original.change()])
                    .await
                    .map_err(database)?;
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(forbidden());
                }
                self.require(
                    &session.operator_id,
                    self.resource(None).await?,
                    Permission::Operate,
                )
                .await?;
                batch
                    .require_project_native_claim(&identity, &claim)
                    .await
                    .map_err(database)?;
                (*batch)
                    .commit(&serde_json::json!({"project_id":original.project,"admitted":true}))
                    .await
                    .map_err(database)?;
                true
            }
        };
        // Started is durably admitted. The original project Git scope is reacquired below
        // and held across every native effect and its observation transaction.
        let state = self
            .store
            .project_native_state(&identity)
            .await
            .map_err(database)?;
        let claim = state.claim.ok_or(ServiceError::Unavailable)?;
        let observed_command =
            CommandId::new(format!("project-observed-{}", original.project.as_str()))
                .map_err(|_| ServiceError::Unavailable)?;
        match self
            .store
            .begin(
                &original.owner,
                &observed_command,
                &value(original)?,
                &workspaces::workspace_scope(&original.project)?,
            )
            .await
            .map_err(database)?
        {
            Operation::Replay(_) => original
                .native
                .observe()
                .await
                .map_err(|_| ServiceError::Unavailable),
            Operation::Write(mut batch) => {
                let mut renewal_error = None;
                if initialize {
                    self.require_project_git_identity(&mut batch, original)
                        .await?;
                    if !batch
                        .session_active(&session.session_id)
                        .await
                        .map_err(database)?
                    {
                        return Err(forbidden());
                    }
                    self.require(
                        &session.operator_id,
                        self.resource(None).await?,
                        Permission::Operate,
                    )
                    .await?;
                    let token = if let Some(credential) = &original.request.source_credential_id {
                        let (revision, secret) = self
                            .credential_material(&session.operator_id, credential)
                            .await?;
                        if original.source_credential_revision != Some(revision) {
                            return Err(ServiceError::Conflict);
                        }
                        Some(
                            ironloom_worktrees::projects::ProjectToken::new(secret)
                                .map_err(|_| ServiceError::Unavailable)?,
                        )
                    } else {
                        if original.source_credential_revision.is_some() {
                            return Err(ServiceError::Conflict);
                        }
                        None
                    };
                    batch
                        .require_project_native_claim(&identity, &claim)
                        .await
                        .map_err(database)?;
                    let native = original.native.initialize_with_token(token.as_ref());
                    tokio::pin!(native);
                    let renewal = tokio::time::sleep(PROJECT_NATIVE_RENEW_INTERVAL);
                    tokio::pin!(renewal);
                    loop {
                        tokio::select! {
                            biased;
                            result = &mut native => { result.map_err(|_| ServiceError::Unavailable)?; break; }
                            _ = &mut renewal, if renewal_error.is_none() => {
                                match self.store.renew_project_native_claim(&identity, &claim, PROJECT_NATIVE_LEASE).await {
                                    Ok(()) => renewal.as_mut().reset(tokio::time::Instant::now() + PROJECT_NATIVE_RENEW_INTERVAL),
                                    Err(error) => renewal_error = Some(database(error)),
                                }
                                // Renewal loss never drops/replaces the admitted native future.
                            }
                        }
                    }
                    if renewal_error.is_none()
                        && let Err(error) =
                            batch.require_project_native_claim(&identity, &claim).await
                    {
                        renewal_error = Some(database(error));
                    }
                }
                original
                    .native
                    .observe()
                    .await
                    .map_err(|_| ServiceError::Unavailable)?;
                batch
                    .observe_project_native(&identity, &claim)
                    .await
                    .map_err(database)?;
                batch.audit(Some(&original.project), "project.repository_initialized", &serde_json::json!({"project_id":original.project,"node":original.node,"imported":original.request.repository.is_some()})).await.map_err(database)?;
                batch
                    .append_changes(&[original.change()])
                    .await
                    .map_err(database)?;
                // Only exact original physical observation is recorded here, not current use.
                (*batch)
                    .commit(&serde_json::json!({"project_id":original.project,"initialized":true}))
                    .await
                    .map_err(database)?;
                if let Some(error) = renewal_error {
                    return Err(error);
                }
                Ok(())
            }
        }
    }

    /// Records an explicit administrator viewer grant before exposing private project content.
    /// Installation administration alone never grants project View, Operate, Approve or Manage.
    pub async fn self_grant_project(
        &self,
        session: AuthenticatedSession,
        project: ProjectId,
        command: CommandId,
    ) -> Result<ProjectSummary, ServiceError> {
        self.authenticated(&session).await?;
        let resource = self.resource(Some(&project)).await?;
        self.require(
            &session.operator_id,
            resource.clone(),
            Permission::SelfGrant,
        )
        .await?;
        let metadata = self
            .store
            .project_metadata(&project)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let key = actor(project.as_str())?;
        let intent = actor(&format!(
            "project-self-grant:{}:{}",
            session.operator_id.as_str(),
            command.as_str()
        ))?;
        match self
            .store
            .begin(
                &session.operator_id,
                &command,
                &serde_json::json!({"operation":"project_self_grant","project_id":project}),
                &actor(&format!("{ACCESS_KIND}:{}", project.as_str()))?,
            )
            .await
            .map_err(database)?
        {
            Operation::Replay(receipt) => {
                if receipt.get("grant_intent").and_then(Value::as_str) != Some(intent.as_str()) {
                    return Err(ServiceError::Unavailable);
                }
            }
            Operation::Write(mut batch) => {
                batch
                    .require_no_pending_grants(ACCESS_KIND, &key)
                    .await
                    .map_err(database)?;
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(forbidden());
                }
                self.require(
                    &session.operator_id,
                    resource.clone(),
                    Permission::SelfGrant,
                )
                .await?;
                let prior = batch.get(ACCESS_KIND, &key).await.map_err(database)?;
                let revision = prior.as_ref().map(|row| row.revision);
                let mut state = match prior {
                    Some(row) => access(row, &metadata)?,
                    None => ProjectAccess {
                        project: project.clone(),
                        owner: metadata.owner,
                        viewers: BTreeSet::new(),
                    },
                };
                state.viewers.insert(session.operator_id.clone());
                batch
                    .put(
                        ACCESS_KIND,
                        &key,
                        Some(&project),
                        None,
                        revision,
                        &value(&state)?,
                    )
                    .await
                    .map_err(database)?;
                let grant_change = batch
                    .grant_intent(
                        &intent,
                        &value(&ProjectGrantIntent {
                            resource_kind: ACCESS_KIND.into(),
                            resource_id: project.clone(),
                            delta: ProjectGrantDelta::SelfGrantViewer {
                                operator: session.operator_id.clone(),
                                command: command.clone(),
                            },
                        })?,
                    )
                    .await
                    .map_err(database)?;
                batch
                    .audit(
                        Some(&project),
                        "project.self_granted",
                        &serde_json::json!({"project_id":project,"permission":Permission::View}),
                    )
                    .await
                    .map_err(database)?;
                batch
                    .append_changes(&grant_change.into_iter().collect::<Vec<_>>())
                    .await
                    .map_err(database)?;
                self.require(
                    &session.operator_id,
                    resource.clone(),
                    Permission::SelfGrant,
                )
                .await?;
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(forbidden());
                }
                (*batch)
                    .commit(&serde_json::json!({"project_id":project,"grant_intent":intent}))
                    .await
                    .map_err(database)?;
            }
        }
        self.synchronize_project_access(&project, &intent).await?;
        self.project_summary(&session, &project).await
    }

    pub(super) async fn synchronize_project_access(
        &self,
        project: &ProjectId,
        operation: &ActorId,
    ) -> Result<(), ServiceError> {
        use ironloom_storage::postgres::GrantDisposition;
        let metadata = self
            .store
            .project_metadata(project)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let mut guard = self
            .store
            .resource_grants(ACCESS_KIND, &actor(project.as_str())?)
            .await
            .map_err(database)?;
        let state = access(
            guard.current().cloned().ok_or(ServiceError::Unavailable)?,
            &metadata,
        )?;
        let saved = guard
            .intent(operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let intent: ProjectGrantIntent =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        if intent.resource_kind != ACCESS_KIND || intent.resource_id != *project {
            return Err(ServiceError::Unavailable);
        }
        let object = format!("project:{}", project.as_str());
        let writes = match intent.delta {
            ProjectGrantDelta::OwnerInit {
                installation,
                owner,
            } => {
                if installation != self.installation
                    || owner != state.owner
                    || operation.as_str() != format!("project-owner:{}", project.as_str())
                {
                    return Err(ServiceError::Unavailable);
                }
                vec![
                    Relationship::new(
                        format!("installation:{}", installation.as_str()),
                        "installation",
                        object.clone(),
                    )
                    .map_err(|_| ServiceError::Unavailable)?,
                    Relationship::new(format!("operator:{}", owner.as_str()), "owner", object)
                        .map_err(|_| ServiceError::Unavailable)?,
                ]
            }
            ProjectGrantDelta::SelfGrantViewer { operator, command } => {
                if !state.viewers.contains(&operator)
                    || operation.as_str()
                        != format!(
                            "project-self-grant:{}:{}",
                            operator.as_str(),
                            command.as_str()
                        )
                {
                    return Err(ServiceError::Unavailable);
                }
                vec![
                    Relationship::new(format!("operator:{}", operator.as_str()), "viewer", object)
                        .map_err(|_| ServiceError::Unavailable)?,
                ]
            }
        };
        match saved.disposition {
            GrantDisposition::Applied => return Ok(()),
            GrantDisposition::Admitted => return Err(ServiceError::Unavailable),
            GrantDisposition::Prepared => {}
        }
        guard.prepare_admission(operation).await.map_err(database)?;
        if *self.reader_shutdown.borrow() {
            return Err(ServiceError::Unavailable);
        }
        guard.commit_admission().await.map_err(database)?;
        self.authority
            .write(writes, vec![])
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        self.store
            .resource_grants(ACCESS_KIND, &actor(project.as_str())?)
            .await
            .map_err(database)?
            .complete_intent(operation)
            .await
            .map_err(database)
    }

    async fn project_summary(
        &self,
        session: &AuthenticatedSession,
        project: &ProjectId,
    ) -> Result<ProjectSummary, ServiceError> {
        self.authenticated(session).await?;
        let resource = self.resource(Some(project)).await?;
        self.require(&session.operator_id, resource.clone(), Permission::View)
            .await?;
        let row = self
            .store
            .project_metadata(project)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let mut permissions = vec![Permission::View];
        for permission in PROJECT_PERMISSIONS {
            match self
                .require(&session.operator_id, resource.clone(), permission.clone())
                .await
            {
                Ok(()) => permissions.push(permission),
                Err(
                    ServiceError::Authentication(AuthenticationError::Forbidden)
                    | ServiceError::ApprovalRequired,
                ) => {}
                Err(error) => return Err(error),
            }
        }
        let node = row.node.ok_or(ServiceError::Unavailable)?;
        let storage = if node == self.infrastructure.node_id
            && project_directory_available(&self.infrastructure.projects_root, project).await
        {
            ProjectStorageState::Available
        } else {
            ProjectStorageState::Unavailable
        };
        ProjectSummary::new(ProjectSummaryData {
            project_id: project.clone(),
            name: row.name,
            owner: row.owner,
            owner_node: node,
            storage,
            last_human_interaction_ms: Counter::new(row.interacted_ms),
            permissions,
        })
        .map_err(ServiceError::Validation)
    }
}
