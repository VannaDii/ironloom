//! Exact compiled template interpreter identities; no template analysis or model-family inference.
use crate::{factory::EngineIdentity, providers::AdapterError};
use ironloom_core::ActorId;

const LLAMA_INTERPRETER: &str = "llama.cpp-jinja";
#[cfg(feature = "embedded-mistral")]
const MISTRAL_INTERPRETER: &str = "mistralrs-minijinja";

/// Returns a pinned driver's interpreter identity without loading or probing any backend.
/// The complete engine identity must still match independently before applying template facts.
pub fn template_interpreter(engine: &EngineIdentity) -> Option<&'static str> {
    if engine.name.as_str() == "llama.cpp" && engine.version.as_str() == super::llama::REVISION {
        return Some(LLAMA_INTERPRETER);
    }
    #[cfg(feature = "embedded-mistral")]
    if engine.name.as_str() == "mistral.rs" && engine.version.as_str() == super::mistral::REVISION {
        return Some(MISTRAL_INTERPRETER);
    }
    None
}

/// Rejects an explicit control unless exact matching facts explicitly permit its label.
pub(crate) fn require_effort(
    selected: Option<&ActorId>,
    supported: Option<&[String]>,
) -> Result<(), AdapterError> {
    if selected.is_some_and(|effort| {
        !supported.is_some_and(|labels| labels.iter().any(|label| label == effort.as_str()))
    }) {
        return Err(AdapterError::Unsupported);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::validation::decode;
    use serde_json::json;

    #[test]
    fn interpreter_requires_exact_pinned_compiled_driver() {
        let mut engine: EngineIdentity = decode(&serde_json::to_vec(&json!({"name":"llama.cpp","version":super::super::llama::REVISION,"backend":"cpu","configuration_hash":"fixture"})).unwrap()).unwrap();
        assert_eq!(template_interpreter(&engine), Some(LLAMA_INTERPRETER));
        let mut changed = (*engine).clone();
        changed.version = ActorId::new("other-build").unwrap();
        engine = EngineIdentity::new(changed).unwrap();
        assert_eq!(template_interpreter(&engine), None);
        let mut changed = (*engine).clone();
        changed.name = ActorId::new("other-engine").unwrap();
        assert_eq!(
            template_interpreter(&EngineIdentity::new(changed).unwrap()),
            None
        );
    }

    #[test]
    fn unknown_and_known_none_never_authorize_explicit_effort() {
        let high = ActorId::new("high").unwrap();
        for facts in [None, Some(&[][..]), Some(&["low".to_string()][..])] {
            assert!(require_effort(Some(&high), facts).is_err());
            assert!(require_effort(None, facts).is_ok());
        }
        assert!(require_effort(Some(&high), Some(&["high".into()])).is_ok());
    }
}
