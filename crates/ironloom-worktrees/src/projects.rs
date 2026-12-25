//! Fixed creator-owned repository initialization under an existing configured project root.
use crate::lifecycle::{WorkspaceError, output};
use base64::{Engine, engine::general_purpose::STANDARD};
use ironloom_core::{ActorId, BranchName, ProjectId, RepositorySlug, git::GitIdentity};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const GIT_BINARY: &str = "/usr/bin/git";
const REPOSITORY_DIRECTORY: &str = "repository";
const INITIAL_BRANCH: &str = "main";
const PROJECT_KEY: &str = "ironloom.project";
const OPERATION_KEY: &str = "ironloom.creation";
const IMPORT_KEY: &str = "ironloom.import";
const INITIAL_MESSAGE: &str = "Initialize project";

/// Fixed official repository source captured before native admission.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSource {
    /// Canonical GitHub repository; arbitrary URLs are not accepted.
    pub repository: RepositorySlug,
    /// Original observed default branch.
    pub branch: BranchName,
    /// Exact observed commit, or unresolved metadata requiring positive native empty-ref proof.
    pub commit: Option<ActorId>,
}
/// Ephemeral GitHub token, never serialized or formatted as secret material.
pub struct ProjectToken(Vec<u8>);
impl std::fmt::Debug for ProjectToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProjectToken([redacted])")
    }
}
impl ProjectToken {
    pub(super) fn authorize(&self, command: &mut Command, url: &str) {
        let mut material = b"x-access-token:".to_vec();
        material.extend_from_slice(&self.0);
        let header = format!("Authorization: Basic {}", STANDARD.encode(&material));
        material.fill(0);
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
            .env("GIT_CONFIG_VALUE_0", header);
    }
    /// Accepts only nonempty single-line token material from the trusted credential resolver.
    pub fn new(bytes: Vec<u8>) -> Result<Self, WorkspaceError> {
        if bytes.is_empty() || bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
            return Err(WorkspaceError);
        }
        Ok(Self(bytes))
    }
}
impl Drop for ProjectToken {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// Exact native repository origin, recorded by the service before any filesystem effect.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRepository {
    root: PathBuf,
    project: ProjectId,
    operation: ActorId,
    source: Option<ProjectSource>,
    identity: GitIdentity,
    date: String,
}
impl ProjectRepository {
    /// Captures an existing configured root and service-assigned identities without creating it.
    /// Display names and arbitrary caller paths never select a repository directory.
    pub async fn prepare(
        root: &Path,
        project: ProjectId,
        operation: ActorId,
        identity: GitIdentity,
    ) -> Result<Self, WorkspaceError> {
        if !root.is_absolute()
            || !crate::files::ordinary_path(project.as_str())
            || project.as_str().contains('/')
        {
            return Err(WorkspaceError);
        }
        directory(root).await?;
        if tokio::fs::try_exists(root.join(project.as_str()))
            .await
            .map_err(|_| WorkspaceError)?
        {
            return Err(WorkspaceError);
        }
        Ok(Self {
            root: root.to_owned(),
            project,
            operation,
            source: None,
            identity,
            date: format!(
                "{} +0000",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| WorkspaceError)?
                    .as_secs()
            ),
        })
    }
    /// Captures one fixed source for the same original project operation without fetching bytes.
    pub async fn prepare_import(
        root: &Path,
        project: ProjectId,
        operation: ActorId,
        source: ProjectSource,
        identity: GitIdentity,
    ) -> Result<Self, WorkspaceError> {
        if source.commit.as_ref().is_some_and(|commit| {
            !matches!(commit.as_str().len(), 40 | 64)
                || !commit.as_str().bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(WorkspaceError);
        }
        let mut original = Self::prepare(root, project, operation, identity).await?;
        original.source = Some(source);
        Ok(original)
    }
    /// Returns the operator identity captured in the original native inputs.
    #[must_use]
    pub fn identity(&self) -> &GitIdentity {
        &self.identity
    }
    /// Returns the immutable service-owned native creation identity.
    #[must_use]
    pub fn operation(&self) -> &ActorId {
        &self.operation
    }
    /// Returns only this service-assigned repository location, never an arbitrary source root.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.root
            .join(self.project.as_str())
            .join(REPOSITORY_DIRECTORY)
    }
    /// Initializes one new empty repository after its original operation is durable.
    /// Existing/partial directories are never replaced or retried; observe the original instead.
    /// The initial empty commit uses only the captured operator identity and original date.
    pub async fn initialize(&self) -> Result<(), WorkspaceError> {
        if self.source.is_some() {
            return Err(WorkspaceError);
        }
        self.initialize_with_token(None).await
    }
    /// Initializes the exact original local source; authentication reaches only trusted Git children.
    /// The caller must durably admit this operation first. No retry or arbitrary URL is accepted.
    pub async fn initialize_with_token(
        &self,
        token: Option<&ProjectToken>,
    ) -> Result<(), WorkspaceError> {
        if self.source.is_none() && token.is_some() {
            return Err(WorkspaceError);
        }
        self.initialize_structure().await?;
        if let Some(source) = &self.source {
            let url = format!("https://github.com/{}.git", source.repository.as_str());
            self.git(&["remote", "add", "origin", &url]).await?;
            if source.commit.is_none() {
                let output = output(self.source_command(source, token, true)?).await?;
                self.record_empty_source(output.status.success(), &output.stdout)
                    .await?;
            } else {
                let result = output(self.source_command(source, token, false)?).await?;
                if !result.status.success() {
                    return Err(WorkspaceError);
                }
                self.materialize_source(source).await?;
            }
        }
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.commit.is_none())
        {
            self.initialize_baseline().await?;
        }
        self.observe().await
    }
    async fn initialize_baseline(&self) -> Result<(), WorkspaceError> {
        let tree = self.git(&["mktree"]).await?;
        let tree = std::str::from_utf8(&tree)
            .map_err(|_| WorkspaceError)?
            .trim();
        let commit = self
            .git(&["commit-tree", tree, "-m", INITIAL_MESSAGE])
            .await?;
        let commit = std::str::from_utf8(&commit)
            .map_err(|_| WorkspaceError)?
            .trim();
        let reference = format!("refs/heads/{INITIAL_BRANCH}");
        let unborn = "0".repeat(commit.len());
        self.git(&["update-ref", &reference, commit, &unborn])
            .await?;
        Ok(())
    }
    async fn observe_baseline(&self) -> Result<(), WorkspaceError> {
        let tree = self.git(&["hash-object", "-t", "tree", "--stdin"]).await?;
        let tree = std::str::from_utf8(&tree)
            .map_err(|_| WorkspaceError)?
            .trim();
        let reference = format!("refs/heads/{INITIAL_BRANCH}");
        let root = self
            .git(&["rev-list", "--max-parents=0", &reference])
            .await?;
        let root = std::str::from_utf8(&root)
            .map_err(|_| WorkspaceError)?
            .trim();
        if !matches!(root.len(), 40 | 64) || !root.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(WorkspaceError);
        }
        let expected = format!(
            "tree {tree}\nauthor {} <{}> {}\ncommitter {} <{}> {}\n\n{INITIAL_MESSAGE}\n",
            self.identity.name,
            self.identity.email,
            self.date,
            self.identity.name,
            self.identity.email,
            self.date
        );
        if self.git(&["cat-file", "commit", root]).await? != expected.as_bytes() {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    async fn initialize_structure(&self) -> Result<(), WorkspaceError> {
        self.validate()?;
        directory(&self.root).await?;
        let project = self.root.join(self.project.as_str());
        tokio::fs::create_dir(&project)
            .await
            .map_err(|_| WorkspaceError)?;
        let repository = self.path();
        tokio::fs::create_dir(&repository)
            .await
            .map_err(|_| WorkspaceError)?;
        self.git(&["init", "--initial-branch", INITIAL_BRANCH])
            .await?;
        self.git(&["config", "--local", PROJECT_KEY, self.project.as_str()])
            .await?;
        self.git(&["config", "--local", OPERATION_KEY, self.operation.as_str()])
            .await?;
        Ok(())
    }
    async fn record_empty_source(
        &self,
        success: bool,
        complete_stdout: &[u8],
    ) -> Result<(), WorkspaceError> {
        if !empty_reference_observation(success, complete_stdout) {
            return Err(WorkspaceError);
        }
        self.git(&["config", "--local", IMPORT_KEY, "empty"])
            .await?;
        Ok(())
    }
    async fn materialize_source(&self, source: &ProjectSource) -> Result<(), WorkspaceError> {
        let commit = source.commit.as_ref().ok_or(WorkspaceError)?;
        let fetched = self
            .git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])
            .await?;
        if fetched != format!("{}\n", commit.as_str()).as_bytes() {
            return Err(WorkspaceError);
        }
        let entries = self
            .git(&["ls-tree", "-r", "--name-only", "-z", commit.as_str()])
            .await?;
        for entry in entries
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            if !crate::files::ordinary_path(std::str::from_utf8(entry).map_err(|_| WorkspaceError)?)
            {
                return Err(WorkspaceError);
            }
        }
        self.git(&[
            "checkout",
            "--detach",
            "--no-recurse-submodules",
            commit.as_str(),
        ])
        .await?;
        if self.git(&["rev-parse", "--verify", "HEAD"]).await? != fetched {
            return Err(WorkspaceError);
        }
        self.git(&["config", "--local", IMPORT_KEY, commit.as_str()])
            .await?;
        Ok(())
    }
    /// Observes only the exact original initialized repository; absence/partial state is unknown.
    /// This never recreates a missing root or resets content; empty origins require the exact original baseline.
    pub async fn observe(&self) -> Result<(), WorkspaceError> {
        self.observe_after(|| {}).await
    }
    async fn observe_after(&self, links_checked: impl FnOnce()) -> Result<(), WorkspaceError> {
        self.validate()?;
        // Git reports real paths, and folders above the configured root may be links. Only the root
        // is resolved, and before the link checks: a folder swapped for a link later still differs.
        let real_root = tokio::fs::canonicalize(&self.root)
            .await
            .map_err(|_| WorkspaceError)?;
        let project = real_root.join(self.project.as_str());
        let repository = project.join(REPOSITORY_DIRECTORY);
        for path in [&self.root, &project, &repository, &repository.join(".git")] {
            directory(path).await?;
        }
        links_checked();
        if self
            .git(&["config", "--local", "--get", PROJECT_KEY])
            .await?
            != format!("{}\n", self.project.as_str()).as_bytes()
            || self
                .git(&["config", "--local", "--get", OPERATION_KEY])
                .await?
                != format!("{}\n", self.operation.as_str()).as_bytes()
            || self.git(&["rev-parse", "--is-bare-repository"]).await? != b"false\n"
            || self.git(&["rev-parse", "--show-toplevel"]).await?
                != format!("{}\n", repository.display()).as_bytes()
        {
            return Err(WorkspaceError);
        }
        if let Some(source) = &self.source {
            if self
                .git(&["config", "--local", "--get", IMPORT_KEY])
                .await?
                != format!(
                    "{}\n",
                    source.commit.as_ref().map_or("empty", ActorId::as_str)
                )
                .as_bytes()
                || self
                    .git(&["config", "--local", "--get", "remote.origin.url"])
                    .await?
                    != format!("https://github.com/{}.git\n", source.repository.as_str()).as_bytes()
            {
                return Err(WorkspaceError);
            }
            if let Some(commit) = &source.commit {
                self.git(&["cat-file", "-e", &format!("{}^{{commit}}", commit.as_str())])
                    .await?;
            }
        }
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.commit.is_none())
        {
            self.observe_baseline().await?;
        }
        Ok(())
    }
    fn source_command(
        &self,
        source: &ProjectSource,
        token: Option<&ProjectToken>,
        observe_refs: bool,
    ) -> Result<Command, WorkspaceError> {
        let url = format!("https://github.com/{}.git", source.repository.as_str());
        let mut command = self.command();
        command.args([
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "http.sslVerify=true",
            "-c",
            "http.extraHeader=",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "submodule.recurse=false",
        ]);
        command.env("GIT_TERMINAL_PROMPT", "0");
        if let Some(token) = token {
            token.authorize(&mut command, &url);
        }
        if observe_refs {
            command.args(["ls-remote", "--symref", "--", &url]);
        } else {
            command.args([
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                &url,
                source.commit.as_ref().ok_or(WorkspaceError)?.as_str(),
            ]);
        }
        Ok(command)
    }
    fn validate(&self) -> Result<(), WorkspaceError> {
        if self
            .date
            .strip_suffix(" +0000")
            .is_none_or(|seconds| seconds.parse::<u64>().is_err())
            || !self.root.is_absolute()
            || !crate::files::ordinary_path(self.project.as_str())
            || self.project.as_str().contains('/')
        {
            return Err(WorkspaceError);
        }
        Ok(())
    }
    fn command(&self) -> Command {
        let mut command = Command::new(GIT_BINARY);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", &self.identity.name)
            .env("GIT_AUTHOR_EMAIL", &self.identity.email)
            .env("GIT_AUTHOR_DATE", &self.date)
            .env("GIT_COMMITTER_NAME", &self.identity.name)
            .env("GIT_COMMITTER_EMAIL", &self.identity.email)
            .env("GIT_COMMITTER_DATE", &self.date)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "commit.gpgSign=false",
                "-C",
            ])
            .arg(self.path())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }
    async fn git(&self, args: &[&str]) -> Result<Vec<u8>, WorkspaceError> {
        let mut command = self.command();
        command.args(args);
        let result = output(command).await?;
        if !result.status.success() {
            return Err(WorkspaceError);
        }
        Ok(result.stdout)
    }
}
fn empty_reference_observation(success: bool, complete_stdout: &[u8]) -> bool {
    success && complete_stdout.is_empty()
}
async fn directory(path: &Path) -> Result<(), WorkspaceError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| WorkspaceError)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        Ok(())
    } else {
        Err(WorkspaceError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture_identity() -> GitIdentity {
        GitIdentity::new(ironloom_core::git::GitIdentityData {
            name: "Project Operator".into(),
            email: "operator@example.invalid".into(),
        })
        .unwrap()
    }
    #[test]
    fn fixed_remote_auth_is_ephemeral_scoped_and_never_an_argument() {
        let source = ProjectSource {
            repository: RepositorySlug::new("owner/repository").unwrap(),
            branch: BranchName::new("main").unwrap(),
            commit: Some(ActorId::new("1111111111111111111111111111111111111111").unwrap()),
        };
        let original = ProjectRepository {
            root: PathBuf::from("/fixture"),
            project: ProjectId::new("project").unwrap(),
            operation: ActorId::new("operation").unwrap(),
            source: Some(source.clone()),
            identity: fixture_identity(),
            date: "1700000000 +0000".into(),
        };
        let token = ProjectToken::new(b"fixture-secret".to_vec()).unwrap();
        assert_eq!(format!("{token:?}"), "ProjectToken([redacted])");
        for refs in [false, true] {
            let private = original
                .source_command(&source, Some(&token), refs)
                .unwrap();
            let args = private
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>();
            assert!(args.contains(&"https://github.com/owner/repository.git"));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.contains("fixture-secret") || arg.contains("Authorization"))
            );
            for fixed in [
                "credential.helper=",
                "http.followRedirects=false",
                "http.sslVerify=true",
                "protocol.allow=never",
                "protocol.https.allow=always",
                "core.hooksPath=/dev/null",
                "submodule.recurse=false",
            ] {
                assert!(args.contains(&fixed));
            }
            let env = private
                .as_std()
                .get_envs()
                .map(|(key, value)| (key.to_str().unwrap(), value.unwrap().to_str().unwrap()))
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(
                env["GIT_CONFIG_KEY_0"],
                "http.https://github.com/owner/repository.git.extraHeader"
            );
            assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
            assert!(env["GIT_CONFIG_VALUE_0"].starts_with("Authorization: Basic "));
            let anonymous = original.source_command(&source, None, refs).unwrap();
            assert!(
                !anonymous
                    .as_std()
                    .get_envs()
                    .any(|(key, _)| key == "GIT_CONFIG_VALUE_0")
            );
        }
        assert!(ProjectToken::new(Vec::new()).is_err());
        assert!(ProjectToken::new(b"token\n".to_vec()).is_err());
        assert!(!empty_reference_observation(false, b""));
        assert!(!empty_reference_observation(true, b"\n"));
        assert!(!empty_reference_observation(
            true,
            b"1111111111111111111111111111111111111111\trefs/heads/other\n"
        ));
        assert!(empty_reference_observation(true, b""));
    }
    #[tokio::test]
    async fn fetched_objects_materialize_only_the_original_commit_and_preserve_dirty_replay() {
        // This prepares local fetched objects, not a network import or a production URL override.
        let root = tempfile::tempdir().unwrap();
        let source_repo = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("fixture-source").unwrap(),
            ActorId::new("fixture-origin").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        source_repo.initialize().await.unwrap();
        tokio::fs::write(source_repo.path().join("approved.txt"), b"original source")
            .await
            .unwrap();
        source_repo
            .git(&["add", "--", "approved.txt"])
            .await
            .unwrap();
        source_repo
            .git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "Fixture source",
            ])
            .await
            .unwrap();
        let sha = source_repo.git(&["rev-parse", "HEAD"]).await.unwrap();
        let commit = ActorId::new(std::str::from_utf8(&sha).unwrap().trim()).unwrap();
        let source = ProjectSource {
            repository: RepositorySlug::new("owner/repository").unwrap(),
            branch: BranchName::new("main").unwrap(),
            commit: Some(commit),
        };
        let original = ProjectRepository::prepare_import(
            root.path(),
            ProjectId::new("imported").unwrap(),
            ActorId::new("original-import").unwrap(),
            source.clone(),
            fixture_identity(),
        )
        .await
        .unwrap();
        original.initialize_structure().await.unwrap();
        original
            .git(&[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repository.git",
            ])
            .await
            .unwrap();
        original
            .git(&[
                "fetch",
                "--no-tags",
                "--",
                source_repo.path().to_str().unwrap(),
                "HEAD",
            ])
            .await
            .unwrap();
        let mut wrong = source.clone();
        wrong.commit = Some(ActorId::new("1111111111111111111111111111111111111111").unwrap());
        assert!(original.materialize_source(&wrong).await.is_err());
        assert!(!original.path().join("approved.txt").exists());
        original.materialize_source(&source).await.unwrap();
        assert_eq!(original.git(&["rev-parse", "HEAD"]).await.unwrap(), sha);
        assert_eq!(
            tokio::fs::read(original.path().join("approved.txt"))
                .await
                .unwrap(),
            b"original source"
        );
        tokio::fs::write(
            original.path().join("approved.txt"),
            b"retained dirty source",
        )
        .await
        .unwrap();
        original.observe().await.unwrap();
        assert!(original.initialize_with_token(None).await.is_err());
        assert_eq!(
            tokio::fs::read(original.path().join("approved.txt"))
                .await
                .unwrap(),
            b"retained dirty source"
        );
        let config = original
            .git(&["config", "--local", "--list"])
            .await
            .unwrap();
        assert!(
            !std::str::from_utf8(&config)
                .unwrap()
                .contains("Authorization")
        );
        let empty = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("fixture-empty").unwrap(),
            ActorId::new("empty-origin").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        empty.initialize_structure().await.unwrap();
        let refs = original
            .git(&[
                "ls-remote",
                "--symref",
                "--",
                empty.path().to_str().unwrap(),
            ])
            .await
            .unwrap();
        assert!(empty_reference_observation(true, &refs));
        let refs = original
            .git(&[
                "ls-remote",
                "--symref",
                "--",
                source_repo.path().to_str().unwrap(),
            ])
            .await
            .unwrap();
        assert!(!empty_reference_observation(true, &refs));
        let empty_source = ProjectSource {
            commit: None,
            ..source
        };
        let empty_import = ProjectRepository::prepare_import(
            root.path(),
            ProjectId::new("imported-empty").unwrap(),
            ActorId::new("empty-import").unwrap(),
            empty_source,
            fixture_identity(),
        )
        .await
        .unwrap();
        empty_import.initialize_structure().await.unwrap();
        empty_import
            .git(&[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repository.git",
            ])
            .await
            .unwrap();
        assert!(empty_import.record_empty_source(true, &refs).await.is_err());
        assert!(empty_import.observe().await.is_err());
        let empty_refs = original
            .git(&[
                "ls-remote",
                "--symref",
                "--",
                empty.path().to_str().unwrap(),
            ])
            .await
            .unwrap();
        empty_import
            .record_empty_source(true, &empty_refs)
            .await
            .unwrap();
        empty_import.initialize_baseline().await.unwrap();
        empty_import.observe().await.unwrap();
        assert!(
            empty_import
                .git(&["rev-parse", "--verify", "HEAD"])
                .await
                .is_ok(),
            "positive empty source receives the configured baseline only after zero-ref proof"
        );
    }
    #[tokio::test]
    async fn original_creation_is_observed_without_reinitializing_or_losing_dirty_work() {
        let root = tempfile::tempdir().unwrap();
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("assigned").unwrap(),
            ActorId::new("creation").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        assert!(!original.path().exists());
        assert!(original.observe().await.is_err());
        original.initialize().await.unwrap();
        tokio::fs::write(original.path().join("kept"), b"existing work")
            .await
            .unwrap();
        original.observe().await.unwrap();
        assert!(original.initialize().await.is_err());
        assert_eq!(
            tokio::fs::read(original.path().join("kept")).await.unwrap(),
            b"existing work"
        );
        assert!(
            original
                .git(&["rev-parse", "--verify", "HEAD"])
                .await
                .is_ok()
        );
        let mut foreign = original.clone();
        foreign.operation = ActorId::new("different-operation").unwrap();
        assert!(foreign.observe().await.is_err());
        assert!(
            ProjectRepository::prepare(
                root.path(),
                original.project.clone(),
                ActorId::new("other").unwrap(),
                fixture_identity()
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn baseline_uses_exact_original_attribution_date_and_unborn_ref_without_repo_fallback() {
        let root = tempfile::tempdir().unwrap();
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("baseline").unwrap(),
            ActorId::new("baseline-operation").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        original.initialize_structure().await.unwrap();
        original
            .git(&["config", "--local", "user.name", "Wrong Repository Author"])
            .await
            .unwrap();
        original
            .git(&["config", "--local", "user.email", "wrong@example.invalid"])
            .await
            .unwrap();
        original.initialize_baseline().await.unwrap();
        original.observe().await.unwrap();
        let head = original.git(&["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(
            original
                .git(&["rev-list", "--count", "HEAD"])
                .await
                .unwrap(),
            b"1\n"
        );
        assert!(
            original
                .git(&["ls-tree", "-r", "HEAD"])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(original.git(&["show", "-s", "--format=%an <%ae>%n%cn <%ce>%n%at%n%ct", "HEAD"]).await.unwrap(), format!("Project Operator <operator@example.invalid>\nProject Operator <operator@example.invalid>\n{}\n{}\n", original.date.split_once(' ').unwrap().0, original.date.split_once(' ').unwrap().0).as_bytes());
        assert!(
            original.initialize_baseline().await.is_err(),
            "unborn-ref CAS never replaces the baseline"
        );
        assert_eq!(original.git(&["rev-parse", "HEAD"]).await.unwrap(), head);
        let mut changed = original.clone();
        changed.date = "1 +0000".into();
        assert!(changed.observe().await.is_err());
        changed = original.clone();
        changed.identity = GitIdentity::new(ironloom_core::git::GitIdentityData {
            name: "Later Operator".into(),
            email: "later@example.invalid".into(),
        })
        .unwrap();
        assert!(changed.observe().await.is_err());
        original.observe().await.unwrap();
        // Replacement refs must not turn a foreign physical root into the original baseline.
        let tree = original.git(&["rev-parse", "HEAD^{tree}"]).await.unwrap();
        let tree = std::str::from_utf8(&tree).unwrap().trim();
        let foreign = original
            .git(&["commit-tree", tree, "-m", "Foreign root"])
            .await
            .unwrap();
        let foreign = std::str::from_utf8(&foreign).unwrap().trim();
        let expected = std::str::from_utf8(&head).unwrap().trim();
        original
            .git(&["update-ref", "refs/heads/main", foreign, expected])
            .await
            .unwrap();
        original.git(&["replace", foreign, expected]).await.unwrap();
        assert!(
            original.observe().await.is_err(),
            "replacement refs cannot impersonate the original baseline"
        );
    }
    #[tokio::test]
    async fn missing_configured_root_and_partial_or_escaping_paths_are_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            ProjectRepository::prepare(
                &root.path().join("missing"),
                ProjectId::new("p").unwrap(),
                ActorId::new("op").unwrap(),
                fixture_identity()
            )
            .await
            .is_err()
        );
        assert!(
            ProjectRepository::prepare(
                root.path(),
                ProjectId::new("../escape").unwrap(),
                ActorId::new("op").unwrap(),
                fixture_identity()
            )
            .await
            .is_err()
        );
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("partial").unwrap(),
            ActorId::new("op").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        tokio::fs::create_dir(root.path().join("partial"))
            .await
            .unwrap();
        assert!(original.initialize().await.is_err());
        assert!(original.observe().await.is_err());
        assert!(!original.path().exists());
    }
    async fn initialized(root: &Path) -> ProjectRepository {
        let original = ProjectRepository::prepare(
            root,
            ProjectId::new("assigned").unwrap(),
            ActorId::new("creation").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        original.initialize().await.unwrap();
        std::fs::write(original.path().join("kept"), b"existing work").unwrap();
        original
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn repository_below_a_linked_parent_folder_is_observed_unchanged() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("real/projects")).unwrap();
        std::os::unix::fs::symlink("real", base.path().join("link")).unwrap();
        let original = initialized(&base.path().join("link/projects")).await;
        let head = original.git(&["rev-parse", "HEAD"]).await.unwrap();
        original.observe().await.unwrap();
        assert_eq!(original.git(&["rev-parse", "HEAD"]).await.unwrap(), head);
        assert_eq!(
            original.git(&["status", "--porcelain"]).await.unwrap(),
            b"?? kept\n"
        );
        assert_eq!(
            std::fs::read(
                base.path()
                    .join("real/projects/assigned/repository")
                    .join("kept")
            )
            .unwrap(),
            b"existing work"
        );
    }
    /// The moved repository is still valid and still carries the original identity, so only its
    /// location can refuse it. A linked root and a linked `.git` are refused by the link checks
    /// alone, because Git reports the expected location for both.
    #[cfg(unix)]
    #[tokio::test]
    async fn repository_reached_through_a_swapped_link_is_refused_before_and_after_link_checks() {
        for (swapped, linked_from_start) in [
            ("", true),
            ("assigned", true),
            ("assigned/repository", true),
            ("assigned/repository/.git", true),
            ("assigned", false),
            ("assigned/repository", false),
        ] {
            let base = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let root = base.path().join("projects");
            std::fs::create_dir(&root).unwrap();
            let original = initialized(&root).await;
            original.observe().await.unwrap();
            let link = if swapped.is_empty() {
                root.clone()
            } else {
                root.join(swapped)
            };
            let moved = outside.path().join("moved");
            let swap = || {
                std::fs::rename(&link, &moved).unwrap();
                std::os::unix::fs::symlink(&moved, &link).unwrap();
            };
            let result = if linked_from_start {
                swap();
                original.observe().await
            } else {
                original.observe_after(swap).await
            };
            assert!(
                result.is_err(),
                "swapped {swapped:?}, linked from start {linked_from_start}"
            );
            assert_eq!(std::fs::read_link(&link).unwrap(), moved);
            assert_eq!(
                std::fs::read(original.path().join("kept")).unwrap(),
                b"existing work"
            );
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn linked_project_paths_are_unavailable_without_following_or_writing_them() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let original = ProjectRepository::prepare(
            root.path(),
            ProjectId::new("p").unwrap(),
            ActorId::new("op").unwrap(),
            fixture_identity(),
        )
        .await
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("p")).unwrap();
        assert!(original.initialize().await.is_err());
        assert!(original.observe().await.is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}
