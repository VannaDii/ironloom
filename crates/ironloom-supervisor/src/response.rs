//! Pure provider-response validation. Viewer lifetime never enters the completion decision.
use ironloom_core::{
    AssignmentId, InferenceId, ItemId, TurnId, WorkerId,
    validation::{ValidationErrors, decode},
};
use ironloom_models::factory::{InferenceRequest, ToolInvocation};
use ironloom_observability::factory::{BillingMode, Usage};
use ironloom_workers::factory::{StreamKind, WorkerEvent};
use std::collections::BTreeSet;

/// Complete normalized response, suitable for matched tool results and a subsequent model request.
pub struct CompletedResponse {
    /// Full assistant text, absent for a tool-only response.
    pub text: Option<String>,
    /// Complete validated calls; argument fragments are never included here.
    pub calls: Vec<ToolInvocation>,
    /// Latest cumulative request usage; absent remains unknown, never an inferred zero.
    pub usage: Option<Usage>,
}
/// One request's isolated response accumulator; it never invokes a tool or changes assignment state.
pub struct ResponseAccumulator {
    assignment: AssignmentId,
    worker: WorkerId,
    turn: TurnId,
    item: ItemId,
    inference: InferenceId,
    billing: BillingMode,
    tools: BTreeSet<ironloom_core::ActorId>,
    text: String,
    calls: Vec<ToolInvocation>,
    usage: Option<Usage>,
    terminal: Option<StreamKind>,
    repetition_window: u64,
    repetition: bool,
}
fn repeated_suffix(text: &str, window: u64) -> bool {
    let Ok(window) = usize::try_from(window) else {
        return false;
    };
    let Some(required) = window.checked_mul(2) else {
        return false;
    };
    if window == 0 || text.len() < required {
        return false;
    }
    let tail: Vec<_> = text.chars().rev().take(required).collect();
    tail.len() == required && tail[..window] == tail[window..]
}
fn invalid(field: &str) -> ValidationErrors {
    ValidationErrors::field(field, "invalid_normalized_response")
}
impl ResponseAccumulator {
    /// Captures only the exact configured request scope and advertised tools.
    pub fn new(request: &InferenceRequest) -> Self {
        Self {
            assignment: request.assignment_id.clone(),
            worker: request.worker_id.clone(),
            turn: request.turn_id.clone(),
            item: request.item_id.clone(),
            inference: request.inference_id.clone(),
            billing: request.selection.billing.clone(),
            tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
            text: String::new(),
            calls: vec![],
            usage: None,
            terminal: None,
            repetition_window: request.controls.repetition_window.get(),
            repetition: false,
        }
    }
    /// Checks fixed identities and complete-call shape before accumulating any generated content.
    /// Returns true only for an explicit terminal response observation, independently from EOF.
    pub fn observe(&mut self, event: &WorkerEvent) -> Result<bool, ValidationErrors> {
        if event.assignment_id != self.assignment
            || event.worker_id != self.worker
            || event.turn_id != self.turn
            || event.item_id != self.item
            || event.inference_id.as_ref() != Some(&self.inference)
            || self.terminal.is_some()
        {
            return Err(invalid("identity"));
        }
        match event.kind {
            StreamKind::TextDelta => {
                for character in event.text.chars() {
                    self.text.push(character);
                    if !self.repetition {
                        self.repetition = repeated_suffix(&self.text, self.repetition_window);
                    }
                }
            }
            StreamKind::ToolReady => {
                let call: ToolInvocation = decode(event.text.as_bytes())?;
                if event.tool_call_id.as_ref() != Some(&call.tool_call_id)
                    || !self.tools.contains(&call.name)
                    || self
                        .calls
                        .iter()
                        .any(|previous| previous.tool_call_id == call.tool_call_id)
                {
                    return Err(invalid("tool_call_id"));
                }
                self.calls.push(call);
            }
            StreamKind::Usage => {
                let usage = event.usage.as_ref().ok_or_else(|| invalid("usage"))?;
                if usage.inference_id != self.inference || usage.billing != self.billing {
                    return Err(invalid("usage"));
                }
                self.usage = Some(usage.clone());
            }
            StreamKind::Completed | StreamKind::Failed | StreamKind::TerminationConfirmed => {
                self.terminal = Some(event.kind.clone())
            }
            StreamKind::Started | StreamKind::Progress | StreamKind::ToolArgumentsDelta => {}
            StreamKind::StateChanged
                if event.state
                    == Some(ironloom_queue::factory::ExecutionState::CancellationRequested) => {}
            _ => return Err(invalid("kind")),
        }
        Ok(self.terminal.is_some())
    }
    /// Reports two adjacent identical configured windows of Unicode text characters.
    /// This is a cancellation signal, never proof that repetitive content is invalid or stopped.
    pub fn repetition_detected(&self) -> bool {
        self.repetition
    }
    /// Returns the current assistant content for immutable history versions, without asserting finality.
    pub fn message(
        &self,
    ) -> Result<Option<ironloom_models::factory::InferenceMessage>, ValidationErrors> {
        if self.text.trim().is_empty() && self.calls.is_empty() {
            return Ok(None);
        }
        ironloom_models::factory::InferenceMessage::new(
            ironloom_models::factory::InferenceMessageData {
                role: ironloom_models::factory::MessageRole::Assistant,
                text: (!self.text.trim().is_empty()).then(|| self.text.clone()),
                tool_calls: self.calls.clone(),
                tool_result: None,
            },
        )
        .map(Some)
    }
    /// Returns the latest cumulative counters for durable accounting, including interrupted responses.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }
    /// Distinguishes kernel-confirmed stop from a provider failure or a cancellation request.
    pub fn termination_confirmed(&self) -> bool {
        self.terminal == Some(StreamKind::TerminationConfirmed)
    }
    /// Completes only an explicit successful response. EOF/failure never authorizes tool dispatch.
    pub fn finish(self) -> Result<CompletedResponse, ValidationErrors> {
        if self.terminal != Some(StreamKind::Completed)
            || self.text.trim().is_empty() && self.calls.is_empty()
        {
            return Err(invalid("completion"));
        }
        Ok(CompletedResponse {
            text: (!self.text.trim().is_empty()).then_some(self.text),
            calls: self.calls,
            usage: self.usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::Counter;
    use ironloom_observability::factory::{UsageBasis, UsageData};
    fn request() -> InferenceRequest {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
        let input = &fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| {
                case["contract"] == "inference_request"
                    && case["expected_errors"].as_array().unwrap().is_empty()
            })
            .unwrap()["input"];
        decode(&serde_json::to_vec(input).unwrap()).unwrap()
    }
    fn event(request: &InferenceRequest, kind: &str, text: &str) -> WorkerEvent {
        decode(&serde_json::to_vec(&serde_json::json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":if matches!(kind,"tool_ready"|"tool_arguments_delta"){Some("next-call")}else{None},"kind":kind,"text":text,"state":if kind=="termination_confirmed"{Some("terminated")}else{None},"usage":null})).unwrap()).unwrap()
    }
    fn usage(request: &InferenceRequest, total: u64) -> WorkerEvent {
        let usage = Usage::new(UsageData {
            inference_id: request.inference_id.clone(),
            input_tokens: Some(Counter::new(10)),
            output_tokens: Some(Counter::new(total)),
            cached_tokens: None,
            basis: UsageBasis::Reported,
            billing: request.selection.billing.clone(),
            cost_micros: None,
            currency: None,
            calculation_basis: None,
        })
        .unwrap();
        let mut output = (*event(request, "progress", "")).clone();
        output.kind = StreamKind::Usage;
        output.usage = Some(usage);
        WorkerEvent::new(output).unwrap()
    }
    #[test]
    fn configured_repetition_window_changes_signal_independently_of_chunking_and_usage() {
        for (window, detected) in [(3, true), (4, false)] {
            let mut input = serde_json::to_value(request()).unwrap();
            input["controls"]["repetition_window"] = serde_json::json!(window.to_string());
            let request: InferenceRequest = decode(&serde_json::to_vec(&input).unwrap()).unwrap();
            for chunks in [vec!["aλ🙂aλ🙂"], vec!["aλ", "🙂a", "λ🙂"]] {
                let mut response = ResponseAccumulator::new(&request);
                response.observe(&usage(&request, 6)).unwrap();
                for chunk in chunks {
                    response
                        .observe(&event(&request, "text_delta", chunk))
                        .unwrap();
                }
                assert_eq!(response.repetition_detected(), detected);
                assert_eq!(
                    response.message().unwrap().unwrap().text.as_deref(),
                    Some("aλ🙂aλ🙂")
                );
                assert_eq!(response.usage().unwrap().output_tokens.unwrap().get(), 6);
                assert!(!response.termination_confirmed());
            }
        }
        assert!(!repeated_suffix("ordinary nonrepeating output", 3));
        assert!(!repeated_suffix("xx", u64::MAX));
    }
    #[test]
    fn only_complete_correlated_calls_survive_successful_response_and_usage_is_latest_cumulative() {
        let request = request();
        let mut response = ResponseAccumulator::new(&request);
        response
            .observe(&event(&request, "text_delta", "Inspecting "))
            .unwrap();
        response
            .observe(&event(&request, "text_delta", "the file."))
            .unwrap();
        response
            .observe(&event(
                &request,
                "tool_arguments_delta",
                "{incomplete untrusted arguments",
            ))
            .unwrap();
        response.observe(&event(&request,"tool_ready",r#"{"tool_call_id":"next-call","name":"read_file","arguments":{"path":"src/lib.rs"}}"#)).unwrap();
        response.observe(&usage(&request, 5)).unwrap();
        response.observe(&usage(&request, 8)).unwrap();
        response.observe(&usage(&request, 8)).unwrap();
        assert!(response.observe(&event(&request, "completed", "")).unwrap());
        let result = response.finish().unwrap();
        assert_eq!(result.text.as_deref(), Some("Inspecting the file."));
        assert_eq!(result.calls.len(), 1);
        assert_eq!(
            result.calls[0].arguments,
            serde_json::json!({"path":"src/lib.rs"})
        );
        assert_eq!(result.usage.unwrap().output_tokens.unwrap().get(), 8);
    }
    #[test]
    fn eof_and_provider_failure_do_not_authorize_tool_execution_or_confirm_termination() {
        let request = request();
        let mut eof = ResponseAccumulator::new(&request);
        eof.observe(&event(&request, "text_delta", "partial"))
            .unwrap();
        assert!(eof.finish().is_err());
        let mut failed = ResponseAccumulator::new(&request);
        failed
            .observe(&event(&request, "failed", "transport interrupted"))
            .unwrap();
        assert!(!failed.termination_confirmed());
        assert!(failed.finish().is_err());
        let mut stopped = ResponseAccumulator::new(&request);
        stopped
            .observe(&event(&request, "termination_confirmed", ""))
            .unwrap();
        assert!(stopped.termination_confirmed());
        assert!(stopped.finish().is_err());
    }
    #[test]
    fn foreign_request_identity_unsupported_or_duplicate_calls_and_billing_changes_are_rejected() {
        let request = request();
        for field in [
            "assignment_id",
            "worker_id",
            "turn_id",
            "item_id",
            "inference_id",
        ] {
            let mut value = serde_json::to_value(event(&request, "text_delta", "foreign")).unwrap();
            value[field] = serde_json::json!("foreign");
            let foreign: WorkerEvent = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(
                ResponseAccumulator::new(&request)
                    .observe(&foreign)
                    .is_err(),
                "{field}"
            );
        }
        let mut response = ResponseAccumulator::new(&request);
        let call = event(
            &request,
            "tool_ready",
            r#"{"tool_call_id":"next-call","name":"read_file","arguments":{"path":"src/lib.rs"}}"#,
        );
        response.observe(&call).unwrap();
        assert!(response.observe(&call).is_err());
        assert!(
            ResponseAccumulator::new(&request)
                .observe(&event(
                    &request,
                    "tool_ready",
                    r#"{"tool_call_id":"next-call","name":"unadvertised","arguments":{}}"#
                ))
                .is_err()
        );
        let mut changed = (*usage(&request, 1)).clone();
        let mut counters = (**changed.usage.as_ref().unwrap()).clone();
        counters.billing = BillingMode::ApiKey;
        changed.usage = Some(Usage::new(counters).unwrap());
        assert!(
            ResponseAccumulator::new(&request)
                .observe(&WorkerEvent::new(changed).unwrap())
                .is_err()
        );
    }
    #[test]
    fn unknown_usage_remains_unknown_and_post_completion_events_are_rejected() {
        let request = request();
        let mut response = ResponseAccumulator::new(&request);
        response.observe(&usage(&request, 10)).unwrap();
        let mut unknown = (*usage(&request, 10)).clone();
        let mut counters = (**unknown.usage.as_ref().unwrap()).clone();
        counters.basis = UsageBasis::Unknown;
        counters.input_tokens = None;
        counters.output_tokens = None;
        unknown.usage = Some(Usage::new(counters).unwrap());
        response
            .observe(&WorkerEvent::new(unknown).unwrap())
            .unwrap();
        assert!(response.usage().unwrap().output_tokens.is_none());
        response
            .observe(&event(&request, "text_delta", "completed text"))
            .unwrap();
        response.observe(&event(&request, "completed", "")).unwrap();
        assert!(
            response
                .observe(&event(&request, "text_delta", "late"))
                .is_err()
        );
        assert_eq!(
            response.finish().unwrap().usage.unwrap().basis,
            UsageBasis::Unknown
        );
    }
}
