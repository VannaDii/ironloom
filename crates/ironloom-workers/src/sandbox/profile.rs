//! Fixed allowlist generated only from validated, existing assignment grants.
use super::{Launch, SandboxError};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const GIT_METADATA_RULE: &str = "(deny file-read* file-write* (regex #\"(^|/)\\.git(/|$)\"))\n";
const PRIVATE_COMPONENT_PATTERN: &str = "(^|/)\\.ironloom(/|$)";
const NESTED_PRIVATE_SUFFIX: &str = "/(.*/)?\\.ironloom(/|$)";
const REGEX_META: &str = ".^$*+?()[]{}|\\";
const DEVELOPER_SELECTOR: &str = "/private/var/db/xcode_select_link";
const DEFAULT_DEVELOPER_ROOT: &str = "/Library/Developer/CommandLineTools";
const MAX_ENTRIES: usize = 1_000_000;
const MAX_DEPTH: usize = 256;
const SYSTEM_READ: [&str; 6] = [
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library/Apple",
    "/private/var/select",
];

fn literal(path: &Path) -> Result<String, SandboxError> {
    let text = path.to_str().ok_or(SandboxError)?;
    // JSON and SBPL share the string escapes needed for these ordinary path bytes.
    // Reject controls rather than admitting language-dependent escape interpretations.
    if text.chars().any(char::is_control) {
        return Err(SandboxError);
    }
    serde_json::to_string(text).map_err(|_| SandboxError)
}

fn directory(path: &Path) -> Result<PathBuf, SandboxError> {
    if !path.is_absolute() {
        return Err(SandboxError);
    }
    let canonical = fs::canonicalize(path).map_err(|_| SandboxError)?;
    // A trusted root can contain the platform's /var→/private/var alias. All later
    // grant components must be actual directories, never an assignment-created alias.
    if !fs::symlink_metadata(&canonical)
        .map_err(|_| SandboxError)?
        .is_dir()
    {
        return Err(SandboxError);
    }
    Ok(canonical)
}

fn developer_root() -> Result<Option<PathBuf>, SandboxError> {
    developer_root_from(
        Path::new(DEVELOPER_SELECTOR),
        Path::new(DEFAULT_DEVELOPER_ROOT),
    )
}
fn developer_root_from(selector: &Path, fallback: &Path) -> Result<Option<PathBuf>, SandboxError> {
    let path = match fs::symlink_metadata(selector) {
        Ok(metadata) if metadata.file_type().is_symlink() && metadata.uid() == 0 => selector,
        Ok(_) => return Err(SandboxError),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(fallback) {
                Ok(_) => fallback,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(SandboxError),
            }
        }
        Err(_) => return Err(SandboxError),
    };
    installed_developer_root(path)
}
fn installed_developer_root(path: &Path) -> Result<Option<PathBuf>, SandboxError> {
    // Removed/dangling installations add no read capability. They are not a
    // prerequisite for commands using only the normal system executables.
    let selected = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(_) => return Err(SandboxError),
    };
    // Only an actual existing developer tree is added, never a worker path or an
    // entire system/home root. Incomplete installations likewise add no grant.
    if !existing_directory(&selected.join("usr/bin"))?
        || !(existing_directory(&selected.join("SDKs"))?
            || existing_directory(&selected.join("Platforms/MacOSX.platform/Developer/SDKs"))?)
    {
        return Ok(None);
    }
    Ok(Some(selected))
}
fn existing_directory(path: &Path) -> Result<bool, SandboxError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(_) => Err(SandboxError),
    }
}

fn beneath(root: &Path, relative: &str) -> Result<PathBuf, SandboxError> {
    let mut current = root.to_path_buf();
    for component in Path::new(relative).components() {
        let Component::Normal(name) = component else {
            return Err(SandboxError);
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current).map_err(|_| SandboxError)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(SandboxError);
        }
    }
    if fs::canonicalize(&current).map_err(|_| SandboxError)? != current {
        return Err(SandboxError);
    }
    Ok(current)
}

fn private_inodes(path: &Path, depth: usize, remaining: &mut usize) -> Result<(), SandboxError> {
    *remaining = remaining.checked_sub(1).ok_or(SandboxError)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| SandboxError)?;
    if metadata.is_file() || metadata.file_type().is_symlink() {
        return if metadata.nlink() == 1 {
            Ok(())
        } else {
            Err(SandboxError)
        };
    }
    if !metadata.is_dir() || depth >= MAX_DEPTH {
        return Err(SandboxError);
    }
    for child in fs::read_dir(path).map_err(|_| SandboxError)? {
        private_inodes(
            &child.map_err(|_| SandboxError)?.path(),
            depth + 1,
            remaining,
        )?;
    }
    Ok(())
}

/// Generated fixed Seatbelt policy for one validated assignment launch.
/// This is confinement policy only; it supplies no process completion or cleanup proof.
pub struct Profile(String);

impl Profile {
    /// Validates actual existing roots/grants and rejects aliases before rendering the policy.
    /// Exact-file grants remain exclusive to descriptor-based file tools, not shell commands.
    pub fn for_launch(launch: &Launch) -> Result<Self, SandboxError> {
        compile(launch).map(Self)
    }

    pub(super) fn allow_helper(&mut self, helper: &Path) -> Result<(), SandboxError> {
        let metadata = fs::symlink_metadata(helper).map_err(|_| SandboxError)?;
        if !helper.is_absolute() || !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(SandboxError);
        }
        self.0.push_str(&format!(
            "(allow file-read* file-map-executable (literal {}))\n",
            literal(helper)?
        ));
        self.0.push_str(&format!(
            "(allow file-read-metadata (path-ancestors {}))\n",
            literal(helper)?
        ));
        Ok(())
    }

    /// Fixed policy text passed directly to the service-selected system Seatbelt launcher.
    /// Callers must not append worker-controlled policy expressions.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn compile(launch: &Launch) -> Result<String, SandboxError> {
    compile_with_developer(launch, developer_root()?)
}
fn compile_with_developer(
    launch: &Launch,
    developer: Option<PathBuf>,
) -> Result<String, SandboxError> {
    launch.validate()?;
    let workspace = directory(&launch.worktree)?;
    let artifacts = directory(&launch.artifact_root)?;
    if workspace.starts_with(&artifacts) || artifacts.starts_with(&workspace) {
        return Err(SandboxError);
    }
    if developer.as_ref().is_some_and(|root| {
        [&workspace, &artifacts]
            .iter()
            .any(|grant| root.starts_with(grant) || grant.starts_with(root))
    }) {
        return Err(SandboxError);
    }
    let artifact = beneath(&artifacts, &launch.paths.artifact_area)?;
    let mut writable = vec![artifact.clone()];
    for path in &launch.paths.write_directories {
        writable.push(beneath(&workspace, path)?);
    }
    let mut remaining = MAX_ENTRIES;
    for path in &writable {
        private_inodes(path, 0, &mut remaining)?;
    }
    let mut profile = String::from(
        "(version 1)\n(deny default)\n(allow process-exec process-fork)\n(allow signal (target self))\n(allow sysctl-read)\n(allow file-read* (literal \"/\"))\n",
    );
    for path in [
        &workspace,
        &artifacts,
        &launch.worktree,
        &launch.artifact_root,
    ] {
        profile.push_str(&format!(
            "(allow file-read-metadata (path-ancestors {}))\n",
            literal(path)?
        ));
    }
    if let Some(root) = &developer {
        profile.push_str(&format!(
            "(allow file-read* file-map-executable (subpath {}))\n(allow file-read-metadata (path-ancestors {}))\n(allow file-read-metadata (literal {}))\n",
            literal(root)?, literal(root)?, literal(Path::new(DEVELOPER_SELECTOR))?
        ));
    }
    for path in SYSTEM_READ
        .iter()
        .map(Path::new)
        .chain([workspace.as_path(), writable[0].as_path()])
    {
        profile.push_str(&format!(
            "(allow file-read* file-map-executable (subpath {}))\n",
            literal(path)?
        ));
    }
    for path in writable {
        profile.push_str(&format!(
            "(allow file-write* (subpath {}))\n",
            literal(&path)?
        ));
    }
    profile.push_str("(allow file-read* file-write-data (literal \"/dev/null\"))\n");
    // No granted subtree may expose repository metadata or private service records,
    // including nested repositories created inside otherwise writable source paths.
    profile.push_str(GIT_METADATA_RULE);
    // Storage may place the trusted role artifact area below its private state root.
    // Exempt only that exact granted subtree from the ancestor-name denial. Private
    // directories created within the role area remain inaccessible as well.
    profile.push_str(&format!(
        "(deny file-read* file-write* (require-all (regex #\"{}\") (require-not (subpath {}))))\n",
        PRIVATE_COMPONENT_PATTERN,
        literal(&artifact)?
    ));
    let escaped: String = artifact
        .to_str()
        .ok_or(SandboxError)?
        .chars()
        .flat_map(|value| {
            if REGEX_META.contains(value) {
                vec!['\\', value]
            } else {
                vec![value]
            }
        })
        .collect();
    let nested = format!("^{escaped}{NESTED_PRIVATE_SUFFIX}");
    profile.push_str(&format!(
        "(deny file-read* file-write* (regex #\"{}\"))\n",
        nested.replace('"', "\\\"")
    ));
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{AssignmentId, WorkerId};
    use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};

    fn launch() -> (tempfile::TempDir, Launch) {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let artifacts = root
            .path()
            .join("project[scope]/.ironloom/artifacts/assignment");
        fs::create_dir_all(workspace.join("source")).unwrap();
        fs::create_dir_all(artifacts.join("role")).unwrap();
        let launch = Launch::new(
            workspace,
            artifacts,
            WorkerPaths::new(WorkerPathsData {
                assignment_id: AssignmentId::new("assignment").unwrap(),
                worker_id: WorkerId::new("worker").unwrap(),
                write_files: vec!["exact-only".into()],
                write_directories: vec!["source".into()],
                artifact_area: "role".into(),
            })
            .unwrap(),
            vec!["/bin/sh".into()],
        )
        .unwrap();
        (root, launch)
    }

    #[test]
    fn missing_developer_tools_add_no_capability_and_untrusted_selection_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let selector = root.path().join("selector");
        let fallback = root.path().join("tools");
        assert_eq!(developer_root_from(&selector, &fallback).unwrap(), None);
        fs::create_dir_all(fallback.join("usr/bin")).unwrap();
        fs::create_dir(fallback.join("SDKs")).unwrap();
        assert_eq!(
            developer_root_from(&selector, &fallback).unwrap(),
            Some(fs::canonicalize(&fallback).unwrap())
        );
        fs::write(&selector, "not an OS-owned selection link").unwrap();
        assert!(developer_root_from(&selector, &fallback).is_err());
    }

    #[test]
    fn removed_and_incomplete_developer_trees_leave_ordinary_shell_available() {
        let (root, launch) = launch();
        let selector = root.path().join("absent-selector");
        let tools = root.path().join("removed-tools");
        let dangling = root.path().join("dangling-selector");
        std::os::unix::fs::symlink(&tools, &dangling).unwrap();
        // This target resolver is called only after the OS selector trust check.
        assert_eq!(installed_developer_root(&dangling).unwrap(), None);
        for incomplete in [false, true] {
            if incomplete {
                fs::create_dir_all(tools.join("usr/bin")).unwrap();
            }
            let selected = developer_root_from(&selector, &tools).unwrap();
            assert_eq!(selected, None);
            let profile = compile_with_developer(&launch, selected).unwrap();
            assert!(!profile.contains(tools.to_str().unwrap()));
            let output = std::process::Command::new("/usr/bin/sandbox-exec")
                .args([
                    "-p",
                    &profile,
                    "/bin/sh",
                    "-c",
                    "printf ordinary > source/optional-tools",
                ])
                .current_dir(fs::canonicalize(&launch.worktree).unwrap())
                .env_clear()
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(launch.worktree.join("source/optional-tools")).unwrap(),
                "ordinary"
            );
        }
        assert!(
            compile_with_developer(&launch, Some(fs::canonicalize(&launch.worktree).unwrap()))
                .is_err()
        );
        assert!(
            compile_with_developer(
                &launch,
                Some(fs::canonicalize(&launch.artifact_root).unwrap())
            )
            .is_err()
        );
        fs::write(&selector, "malformed selector").unwrap();
        assert!(developer_root_from(&selector, &tools).is_err());
    }

    #[test]
    fn writable_grants_allow_internal_symlinks_but_reject_root_aliases_and_hardlinks() {
        let (root, launch) = launch();
        assert!(compile(&launch).is_ok());
        fs::write(root.path().join("outside"), "retain").unwrap();
        fs::hard_link(
            root.path().join("outside"),
            launch.worktree.join("source/alias"),
        )
        .unwrap();
        assert!(compile(&launch).is_err());
        fs::remove_file(launch.worktree.join("source/alias")).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("outside"),
            launch.worktree.join("source/alias"),
        )
        .unwrap();
        assert!(compile(&launch).is_ok());
        fs::remove_file(launch.worktree.join("source/alias")).unwrap();
        fs::remove_dir(launch.worktree.join("source")).unwrap();
        std::os::unix::fs::symlink(root.path(), launch.worktree.join("source")).unwrap();
        assert!(compile(&launch).is_err());
    }

    #[test]
    fn actual_descendants_inherit_policy_and_late_symlinks_do_not_expand_it() {
        let (root, launch) = launch();
        let internal_target = launch.worktree.join("source/target");
        fs::write(&internal_target, "initial").unwrap();
        let internal_alias = launch.worktree.join("source/build-link");
        std::os::unix::fs::symlink(&internal_target, &internal_alias).unwrap();
        let profile = Profile::for_launch(&launch).unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, "retain").unwrap();
        let alias = launch.worktree.join("source/late-alias");
        std::os::unix::fs::symlink(&outside, &alias).unwrap();
        let allowed = launch.worktree.join("source/child-output");
        let result = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", profile.as_str(), "/bin/sh", "-c",
                "/bin/sh -c 'printf child > \"$1\"; printf linked > \"$3\"; if printf corrupt > \"$2\"; then exit 9; fi' fixture \"$1\" \"$2\" \"$3\" & wait"])
            .arg("fixture").arg(&allowed).arg(&alias)
            .arg(&internal_alias)
            .current_dir(fs::canonicalize(&launch.worktree).unwrap())
            .env_clear().output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read_to_string(allowed).unwrap(), "child");
        assert_eq!(fs::read_to_string(outside).unwrap(), "retain");
        assert_eq!(fs::read_to_string(internal_target).unwrap(), "linked");
    }

    #[test]
    fn actual_seatbelt_denies_new_hardlink_alias_to_read_only_source() {
        let (_root, launch) = launch();
        let original = launch.worktree.join("read-only");
        let alias = launch.worktree.join("source/alias");
        fs::write(&original, "retain").unwrap();
        let result = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &compile(&launch).unwrap(), "/bin/ln"])
            .arg(&original)
            .arg(&alias)
            .current_dir(fs::canonicalize(&launch.worktree).unwrap())
            .env_clear()
            .output()
            .unwrap();
        assert!(!result.status.success(), "hardlink unexpectedly permitted");
        assert!(!alias.exists());
        assert_eq!(fs::read_to_string(original).unwrap(), "retain");
    }

    #[test]
    fn actual_seatbelt_allows_only_granted_writes_and_denies_private_paths() {
        let (root, launch) = launch();
        fs::create_dir(launch.worktree.join(".git")).unwrap();
        fs::create_dir(launch.worktree.join("source/.ironloom")).unwrap();
        fs::create_dir(launch.artifact_root.join("role/.ironloom")).unwrap();
        fs::create_dir(launch.artifact_root.join("role/.git")).unwrap();
        fs::create_dir(
            launch
                .artifact_root
                .parent()
                .unwrap()
                .join("other-assignment"),
        )
        .unwrap();
        let allowed = launch.worktree.join("source/allowed");
        let artifact = launch.artifact_root.join("role/output");
        let ordinary_dotfile = launch.worktree.join("source/.gitignore");
        let denied = [
            root.path().join("outside"),
            launch.worktree.join("exact-only"),
            launch.worktree.join(".git/config"),
            launch.worktree.join("source/.ironloom/private"),
            launch.artifact_root.join("other-role"),
            launch.artifact_root.join("role/.ironloom/private"),
            launch.artifact_root.join("role/.git/config"),
            launch
                .artifact_root
                .parent()
                .unwrap()
                .join("other-assignment/output"),
            launch
                .artifact_root
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("credential"),
        ];
        for path in [&allowed, &artifact, &ordinary_dotfile]
            .into_iter()
            .chain(denied.iter())
        {
            let result = std::process::Command::new("/usr/bin/sandbox-exec")
                .args([
                    "-p",
                    &compile(&launch).unwrap(),
                    "/bin/sh",
                    "-c",
                    "printf owned > \"$1\"",
                    "fixture",
                ])
                .arg(path)
                .current_dir(fs::canonicalize(&launch.worktree).unwrap())
                .env_clear()
                .output()
                .unwrap();
            if path == &allowed || path == &artifact || path == &ordinary_dotfile {
                assert!(
                    result.status.success(),
                    "path {} status {} stderr {}",
                    path.display(),
                    result.status,
                    String::from_utf8_lossy(&result.stderr)
                );
                assert_eq!(fs::read_to_string(path).unwrap(), "owned");
            } else {
                assert!(
                    !result.status.success(),
                    "unexpected permitted path: {}",
                    path.display()
                );
                assert!(
                    !path.exists(),
                    "unexpected created path: {}",
                    path.display()
                );
            }
        }
        // Existing private bytes must not become readable through the role exception.
        for path in &denied[2..] {
            fs::write(path, "private bytes").unwrap();
            let result = std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &compile(&launch).unwrap(), "/bin/cat"])
                .arg(path)
                .env_clear()
                .output()
                .unwrap();
            assert!(
                !result.status.success(),
                "private read permitted: {}",
                path.display()
            );
            assert!(result.stdout.is_empty());
            assert_eq!(fs::read_to_string(path).unwrap(), "private bytes");
        }
    }
}
