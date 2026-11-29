//! Pure normalization of the pinned llama.cpp /props template metadata, without HTTP or execution.
use super::{llama::REVISION, templates::template_interpreter};
use crate::factory::{
    CapabilitySupport, EngineIdentity, TemplateCapabilities, TemplateCapabilitiesData,
};
use ironloom_core::ActorId;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Exact source variant selected by the trusted caller, never inferred from response capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemplateVariant {
    /// Effective default source, including an explicit file override.
    Default,
    /// The separately supplied tool_use source used by tool-bearing requests.
    ToolUse,
}

/// Binds pinned /props formatting facts to the original engine and exact verified template source.
///
/// The caller must authenticate the response against its original owned helper/generation and
/// provide the full admitted engine identity and exact source from verified inventory. This pure
/// function neither establishes that ownership nor verifies inventory. It preserves UTF-8 bytes,
/// including whitespace; it never renders, rewrites or guesses a template or model capability.
/// Missing, malformed, mismatched or ambiguous facts return None. A successful record describes
/// formatting only, not model ability, memory fit, backend qualification or current authorization.
///
/// Pinned server-context.cpp get_res_props emits one aggregate chat_template_caps object; pinned
/// common/chat.cpp common_chat_templates_get_caps prefers tool_use when present. Therefore those
/// aggregate facts cannot authorize a distinct default template.
pub fn normalize(
    props: &Value,
    engine: &EngineIdentity,
    expected_source: &str,
    variant: TemplateVariant,
) -> Option<TemplateCapabilities> {
    if engine.name.as_str() != "llama.cpp" || engine.version.as_str() != REVISION {
        return None;
    }
    let interpreter = template_interpreter(engine)?;
    let props = props.as_object()?;
    let default = props.get("chat_template")?.as_str()?;
    let tool_use = match props.get("chat_template_tool_use") {
        Some(value) => Some(value.as_str()?),
        None => None,
    };
    let selected = match variant {
        TemplateVariant::Default => {
            if tool_use.is_some_and(|source| source != expected_source) {
                return None;
            }
            default
        }
        TemplateVariant::ToolUse => tool_use?,
    };
    if selected != expected_source {
        return None;
    }
    let caps = props.get("chat_template_caps")?.as_object()?;
    let tools = caps.get("supports_tools")?.as_bool()?;
    let tool_calls = caps.get("supports_tool_calls")?.as_bool()?;
    let supports_effort = caps.get("supports_reasoning_effort")?.as_bool()?;
    let levels = labels(caps.get("reasoning_effort_levels")?)?;
    let rejected = labels(caps.get("reasoning_effort_rejected")?)?;
    let level_set: BTreeSet<_> = levels.iter().collect();
    if rejected.iter().any(|label| level_set.contains(label)) {
        return None;
    }
    let reasoning_efforts = if supports_effort {
        if levels.is_empty() {
            // Pinned caps.cpp leaves both lists empty if every level render fails.
            if !rejected.is_empty() {
                return None;
            }
            None
        } else {
            Some(levels)
        }
    } else {
        if !levels.is_empty() || !rejected.is_empty() {
            return None;
        }
        Some(vec![])
    };
    TemplateCapabilities::new(TemplateCapabilitiesData {
        template_sha256: ActorId::new(hex::encode(Sha256::digest(expected_source.as_bytes())))
            .ok()?,
        engine: engine.clone(),
        interpreter: ActorId::new(interpreter).ok()?,
        tools: if tools && tool_calls {
            CapabilitySupport::Supported
        } else {
            CapabilitySupport::Unsupported
        },
        reasoning_efforts,
    })
    .ok()
}

fn labels(value: &Value) -> Option<Vec<ActorId>> {
    let labels: Vec<_> = value
        .as_array()?
        .iter()
        .map(|label| ActorId::new(label.as_str()?).ok())
        .collect::<Option<_>>()?;
    if labels.iter().collect::<BTreeSet<_>>().len() != labels.len() {
        return None;
    }
    Some(labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::validation::decode;
    use serde_json::json;

    const SOURCE: &str = "  {{ messages }}\r\n café 🧵 ";
    fn engine() -> EngineIdentity {
        decode(&serde_json::to_vec(&json!({"name":"llama.cpp","version":REVISION,"backend":"cpu","configuration_hash":"original-configuration"})).unwrap()).unwrap()
    }
    fn props() -> Value {
        json!({"chat_template":SOURCE,"chat_template_caps":{"supports_tools":true,"supports_tool_calls":true,"supports_reasoning_effort":true,"reasoning_effort_levels":["minimal","high","max"],"reasoning_effort_rejected":["low"]}})
    }
    #[test]
    fn binds_exact_bytes_and_original_full_identity_without_inventing_labels() {
        let engine = engine();
        let facts = normalize(&props(), &engine, SOURCE, TemplateVariant::Default).unwrap();
        assert_eq!(facts.engine, engine);
        assert_eq!(
            facts.interpreter.as_str(),
            template_interpreter(&engine).unwrap()
        );
        assert_eq!(
            facts.template_sha256.as_str(),
            hex::encode(Sha256::digest(SOURCE.as_bytes()))
        );
        assert_eq!(facts.tools, CapabilitySupport::Supported);
        assert_eq!(
            facts
                .reasoning_efforts
                .as_ref()
                .unwrap()
                .iter()
                .map(ActorId::as_str)
                .collect::<Vec<_>>(),
            vec!["minimal", "high", "max"]
        );
        assert!(normalize(&props(), &engine, SOURCE.trim(), TemplateVariant::Default).is_none());
        for field in ["name", "version"] {
            let mut changed = serde_json::to_value(&engine).unwrap();
            changed[field] = json!("foreign");
            assert!(
                normalize(
                    &props(),
                    &serde_json::from_value(changed).unwrap(),
                    SOURCE,
                    TemplateVariant::Default
                )
                .is_none()
            );
        }
        let mut changed = (*engine).clone();
        changed.configuration_hash = ActorId::new("another-original-configuration").unwrap();
        let changed = EngineIdentity::new(changed).unwrap();
        // Identity comes from the trusted caller, never response build_info or model_alias.
        let mut misleading = props();
        misleading["build_info"] = json!("foreign response build description");
        misleading["model_alias"] = json!("another-alias");
        assert_eq!(
            normalize(&misleading, &changed, SOURCE, TemplateVariant::Default)
                .unwrap()
                .engine,
            changed
        );
    }

    #[test]
    fn aggregate_tool_use_facts_never_apply_to_a_distinct_default() {
        let mut props = props();
        props["chat_template_tool_use"] = json!("distinct tools variant");
        assert!(normalize(&props, &engine(), SOURCE, TemplateVariant::Default).is_none());
        let tools = normalize(
            &props,
            &engine(),
            "distinct tools variant",
            TemplateVariant::ToolUse,
        )
        .unwrap();
        assert_eq!(
            tools.template_sha256.as_str(),
            hex::encode(Sha256::digest("distinct tools variant"))
        );
        assert!(normalize(&props, &engine(), SOURCE, TemplateVariant::ToolUse).is_none());
        props["chat_template_tool_use"] = json!(SOURCE);
        assert!(normalize(&props, &engine(), SOURCE, TemplateVariant::Default).is_some());
        props["chat_template_tool_use"] = json!("");
        assert!(normalize(&props, &engine(), SOURCE, TemplateVariant::Default).is_none());
        // Empty source is preserved if it is exactly the selected effective source.
        props["chat_template"] = json!("");
        assert!(normalize(&props, &engine(), "", TemplateVariant::Default).is_some());
        props
            .as_object_mut()
            .unwrap()
            .remove("chat_template_tool_use");
        assert!(normalize(&props, &engine(), "", TemplateVariant::ToolUse).is_none());
    }

    #[test]
    fn failed_level_analysis_remains_unknown_and_complete_absence_is_known_none() {
        let mut props = props();
        props["chat_template_caps"]["reasoning_effort_levels"] = json!([]);
        props["chat_template_caps"]["reasoning_effort_rejected"] = json!([]);
        assert!(
            normalize(&props, &engine(), SOURCE, TemplateVariant::Default)
                .unwrap()
                .reasoning_efforts
                .is_none()
        );
        props["chat_template_caps"]["supports_reasoning_effort"] = json!(false);
        assert_eq!(
            normalize(&props, &engine(), SOURCE, TemplateVariant::Default)
                .unwrap()
                .reasoning_efforts,
            Some(vec![])
        );
        for field in ["supports_tools", "supports_tool_calls"] {
            let mut denied = props.clone();
            denied["chat_template_caps"][field] = json!(false);
            assert_eq!(
                normalize(&denied, &engine(), SOURCE, TemplateVariant::Default)
                    .unwrap()
                    .tools,
                CapabilitySupport::Unsupported
            );
        }
    }

    #[test]
    fn missing_malformed_and_contradictory_fields_produce_no_facts() {
        let original = props();
        for field in ["chat_template", "chat_template_caps"] {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(normalize(&missing, &engine(), SOURCE, TemplateVariant::Default).is_none());
        }
        for field in [
            "supports_tools",
            "supports_tool_calls",
            "supports_reasoning_effort",
            "reasoning_effort_levels",
            "reasoning_effort_rejected",
        ] {
            let mut missing = original.clone();
            missing["chat_template_caps"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                normalize(&missing, &engine(), SOURCE, TemplateVariant::Default).is_none(),
                "{field}"
            );
            for invalid in [Value::Null, json!("wrong-type"), json!(17)] {
                let mut malformed = original.clone();
                malformed["chat_template_caps"][field] = invalid;
                assert!(
                    normalize(&malformed, &engine(), SOURCE, TemplateVariant::Default).is_none(),
                    "{field}"
                );
            }
        }
        for (field, value) in [
            ("reasoning_effort_levels", json!(["high", "high"])),
            ("reasoning_effort_levels", json!([" "])),
            ("reasoning_effort_levels", json!([true])),
            ("reasoning_effort_rejected", json!(["low", "low"])),
            ("reasoning_effort_rejected", json!(["high"])),
            ("reasoning_effort_levels", json!([])),
            ("supports_reasoning_effort", json!(false)),
        ] {
            let mut malformed = original.clone();
            malformed["chat_template_caps"][field] = value;
            assert!(
                normalize(&malformed, &engine(), SOURCE, TemplateVariant::Default).is_none(),
                "{field}"
            );
        }
        for malformed in [Value::Null, json!({}), json!([])] {
            assert!(normalize(&malformed, &engine(), SOURCE, TemplateVariant::Default).is_none());
        }
        for malformed in [Value::Null, json!(false), json!([])] {
            let mut bad_variant = original.clone();
            bad_variant["chat_template_tool_use"] = malformed;
            assert!(normalize(&bad_variant, &engine(), SOURCE, TemplateVariant::Default).is_none());
        }
    }

    #[test]
    fn extracted_gguf_sources_remain_distinct_inputs_to_normalization() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"GGUF").unwrap();
        file.write_all(&3u32.to_le_bytes()).unwrap();
        file.write_all(&0u64.to_le_bytes()).unwrap();
        file.write_all(&2u64.to_le_bytes()).unwrap();
        let tool_source = "{{ tools }} exact named template";
        for (key, source) in [
            ("tokenizer.chat_template", SOURCE),
            ("tokenizer.chat_template.tool_use", tool_source),
        ] {
            file.write_all(&(key.len() as u64).to_le_bytes()).unwrap();
            file.write_all(key.as_bytes()).unwrap();
            file.write_all(&8u32.to_le_bytes()).unwrap();
            file.write_all(&(source.len() as u64).to_le_bytes())
                .unwrap();
            file.write_all(source.as_bytes()).unwrap();
        }
        let sources = super::super::gguf::template_sources(file.path()).unwrap();
        let mut props = props();
        props["chat_template_tool_use"] = json!(tool_source);
        assert!(
            normalize(
                &props,
                &engine(),
                sources.default.as_deref().unwrap(),
                TemplateVariant::Default
            )
            .is_none()
        );
        let facts = normalize(
            &props,
            &engine(),
            sources.tool_use.as_deref().unwrap(),
            TemplateVariant::ToolUse,
        )
        .unwrap();
        assert_eq!(
            facts.template_sha256.as_str(),
            hex::encode(Sha256::digest(tool_source.as_bytes()))
        );
    }
}
