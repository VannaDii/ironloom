//! Exact selected-template facts; reads template bytes only, never weights or engine state.
use ironloom_models::{
    engines::templates::template_interpreter,
    factory::{
        CapabilitySupport, EngineIdentity, FileChecksumProvenance, ModelCard, ModelFileMetadata,
    },
};
use ironloom_service::factory::ServiceError;
use sha2::{Digest, Sha256};
use std::path::{Component, Path};
use tokio::io::AsyncReadExt;

const HASH_BUFFER_BYTES: usize = 8192;
type Facts = (CapabilitySupport, Option<Vec<String>>);
const UNKNOWN: Facts = (CapabilitySupport::Unknown, None);

/// Applies recorded formatting facts only to the exact selected verified template and interpreter.
/// Missing or mismatched facts remain unknown; this never analyzes a template or loads a model.
pub(super) async fn selected(
    root: &Path,
    template: Option<&Path>,
    files: &[ModelFileMetadata],
    model: &ModelCard,
    engine: &EngineIdentity,
) -> Result<Facts, ServiceError> {
    let (Some(relative), Some(facts), Some(interpreter)) = (
        template,
        model.template_capabilities.as_ref(),
        template_interpreter(engine),
    ) else {
        return Ok(UNKNOWN);
    };
    if facts.engine != *engine || facts.interpreter.as_str() != interpreter {
        return Ok(UNKNOWN);
    }
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(ServiceError::Unavailable);
    }
    let Some(file) = files.iter().find(|file| Path::new(&file.path) == relative) else {
        return Ok(UNKNOWN);
    };
    let Some(expected) = &file.sha256 else {
        return Ok(UNKNOWN);
    };
    if !matches!(
        file.checksum_provenance,
        FileChecksumProvenance::Computed | FileChecksumProvenance::PublisherVerified
    ) || !expected
        .as_str()
        .eq_ignore_ascii_case(facts.template_sha256.as_str())
    {
        return Ok(UNKNOWN);
    }
    let path = tokio::fs::canonicalize(root.join(relative))
        .await
        .map_err(|_| ServiceError::Unavailable)?;
    if !path.starts_with(root) {
        return Err(ServiceError::Unavailable);
    }
    if !tokio::fs::metadata(&path)
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .is_file()
    {
        return Err(ServiceError::Unavailable);
    }
    let mut input = tokio::fs::File::open(path)
        .await
        .map_err(|_| ServiceError::Unavailable)?;
    if !input
        .metadata()
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .is_file()
    {
        return Err(ServiceError::Unavailable);
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; HASH_BUFFER_BYTES];
    loop {
        let count = input
            .read(&mut buffer)
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    if !hex::encode(hash.finalize()).eq_ignore_ascii_case(expected.as_str()) {
        return Ok(UNKNOWN);
    }
    Ok((
        facts.tools.clone(),
        facts.reasoning_efforts.as_ref().map(|labels| {
            labels
                .iter()
                .map(|label| label.as_str().to_owned())
                .collect()
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{ActorId, validation::decode};
    use serde_json::json;

    fn fixture() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        EngineIdentity,
        ModelCard,
        Vec<ModelFileMetadata>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        // Production passes an already resolved installation root.
        let root = directory.path().canonicalize().unwrap();
        let content = "explicit fixture template; no rendering";
        std::fs::write(root.join("selected.jinja"), content).unwrap();
        let digest = hex::encode(Sha256::digest(content));
        let engine: EngineIdentity = decode(&serde_json::to_vec(&json!({"name":"llama.cpp","version":ironloom_models::engines::llama::REVISION,"backend":"cpu","configuration_hash":"fixture"})).unwrap()).unwrap();
        let model = decode(&serde_json::to_vec(&json!({"repository_id":"publisher/model","model_id":"model","source":{"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"pinned","access":"accessible"},"template_capabilities":{"template_sha256":digest.to_uppercase(),"engine":engine,"interpreter":template_interpreter(&engine).unwrap(),"tools":"supported","reasoning_efforts":["high"]}})).unwrap()).unwrap();
        let file = decode(&serde_json::to_vec(&json!({"path":"selected.jinja","bytes":content.len().to_string(),"sha256":digest,"checksum_provenance":"computed"})).unwrap()).unwrap();
        (directory, root, engine, model, vec![file])
    }

    #[tokio::test]
    async fn only_matching_verified_explicit_template_authorizes_exact_facts() {
        let (_directory, root, engine, model, files) = fixture();
        let path = Some(Path::new("selected.jinja"));
        assert_eq!(
            selected(&root, path, &files, &model, &engine)
                .await
                .unwrap(),
            (CapabilitySupport::Supported, Some(vec!["high".into()]))
        );
        assert_eq!(
            selected(&root, None, &files, &model, &engine)
                .await
                .unwrap(),
            UNKNOWN
        );
        assert_eq!(
            selected(
                &root,
                Some(Path::new("unselected.jinja")),
                &files,
                &model,
                &engine
            )
            .await
            .unwrap(),
            UNKNOWN
        );
        for change in [
            "engine",
            "interpreter",
            "digest",
            "missing",
            "efforts-none",
            "efforts-empty",
        ] {
            let mut changed = (*model).clone();
            let mut facts = (*changed.template_capabilities.clone().unwrap()).clone();
            match change {
                "engine" => {
                    let mut identity = (*facts.engine).clone();
                    identity.configuration_hash = ActorId::new("other-config").unwrap();
                    facts.engine = EngineIdentity::new(identity).unwrap();
                }
                "interpreter" => facts.interpreter = ActorId::new("different-interpreter").unwrap(),
                "digest" => facts.template_sha256 = ActorId::new("b".repeat(64)).unwrap(),
                "efforts-none" => facts.reasoning_efforts = None,
                "efforts-empty" => facts.reasoning_efforts = Some(vec![]),
                _ => {}
            }
            changed.template_capabilities = if change == "missing" {
                None
            } else {
                Some(ironloom_models::factory::TemplateCapabilities::new(facts).unwrap())
            };
            let result = selected(
                &root,
                path,
                &files,
                &ModelCard::new(changed).unwrap(),
                &engine,
            )
            .await
            .unwrap();
            match change {
                "efforts-none" => assert_eq!(result, (CapabilitySupport::Supported, None)),
                "efforts-empty" => assert_eq!(result, (CapabilitySupport::Supported, Some(vec![]))),
                _ => assert_eq!(result, UNKNOWN, "{change}"),
            }
        }
        for provenance in [
            FileChecksumProvenance::Unknown,
            FileChecksumProvenance::Publisher,
        ] {
            let mut file = (*files[0]).clone();
            file.checksum_provenance = provenance;
            assert_eq!(
                selected(
                    &root,
                    path,
                    &[ModelFileMetadata::new(file).unwrap()],
                    &model,
                    &engine
                )
                .await
                .unwrap(),
                UNKNOWN
            );
        }
        let mut verified_publisher = (*files[0]).clone();
        verified_publisher.checksum_provenance = FileChecksumProvenance::PublisherVerified;
        assert_eq!(
            selected(
                &root,
                path,
                &[ModelFileMetadata::new(verified_publisher).unwrap()],
                &model,
                &engine
            )
            .await
            .unwrap(),
            (CapabilitySupport::Supported, Some(vec!["high".into()]))
        );
        std::fs::write(root.join("selected.jinja"), "replaced template bytes").unwrap();
        assert_eq!(
            selected(&root, path, &files, &model, &engine)
                .await
                .unwrap(),
            UNKNOWN
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_template_must_remain_inside_its_verified_installation() {
        let (_directory, root, engine, model, files) = fixture();
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("outside");
        std::fs::copy(root.join("selected.jinja"), &outside).unwrap();
        std::fs::remove_file(root.join("selected.jinja")).unwrap();
        std::os::unix::fs::symlink(outside, root.join("selected.jinja")).unwrap();
        assert!(
            selected(
                &root,
                Some(Path::new("selected.jinja")),
                &files,
                &model,
                &engine
            )
            .await
            .is_err()
        );
        assert!(
            selected(
                &root,
                Some(Path::new("../selected.jinja")),
                &files,
                &model,
                &engine
            )
            .await
            .is_err()
        );
    }
}
