//! Atomic native presentation changes; pending prompts never become execution authority.
use ironloom_core::{ConversationId, Counter, TurnId};
use ironloom_native::{
    relay::{Peer, RelayError},
    views::View,
};
use ironloom_service::factory::ReplayCursor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Projection {
    pub cursor: ReplayCursor,
    pub snapshot_cursor: ReplayCursor,
    pub snapshot_revision: Counter,
    pub active_turn_id: Option<TurnId>,
    pub prompts: BTreeMap<String, Value>,
    pub seen_prompts: BTreeMap<String, Value>,
    pub last_commit: Option<Value>,
}
impl Projection {
    pub fn new(view: &View) -> Result<Self, RelayError> {
        if view.cursor.conversation_id != view.snapshot_cursor.conversation_id {
            return Err(RelayError::Protocol);
        }
        Ok(Self {
            cursor: view.cursor.clone(),
            snapshot_cursor: view.snapshot_cursor.clone(),
            snapshot_revision: view.snapshot_revision,
            active_turn_id: view.active_turn_id.clone(),
            prompts: BTreeMap::new(),
            seen_prompts: BTreeMap::new(),
            last_commit: None,
        })
    }
    pub fn view(&self, peer: Peer) -> View {
        View {
            peer,
            cursor: self.cursor.clone(),
            snapshot_cursor: self.snapshot_cursor.clone(),
            snapshot_revision: self.snapshot_revision,
            active_turn_id: self.active_turn_id.clone(),
        }
    }
    pub fn matches(&self, view: &View) -> bool {
        self.cursor == view.cursor
            && self.snapshot_cursor == view.snapshot_cursor
            && self.snapshot_revision == view.snapshot_revision
            && self.active_turn_id == view.active_turn_id
    }
    /// Computes the whole replacement before mutation so conflicts cannot partially resolve prompts.
    pub fn reconcile(
        &self,
        conversation: &ConversationId,
        prompts: Vec<Value>,
    ) -> Result<(BTreeMap<String, Value>, Vec<Value>), RelayError> {
        let mut current = BTreeMap::new();
        let mut messages = Vec::new();
        for prompt in prompts {
            let id = prompt
                .get("id")
                .and_then(Value::as_str)
                .ok_or(RelayError::Protocol)?
                .to_owned();
            if prompt.pointer("/params/threadId").and_then(Value::as_str)
                != Some(conversation.as_str())
                || current.insert(id.clone(), prompt.clone()).is_some()
            {
                return Err(RelayError::Protocol);
            }
            match self.seen_prompts.get(&id).or_else(|| self.prompts.get(&id)) {
                Some(previous) if previous != &prompt => return Err(RelayError::Protocol),
                Some(_) => {}
                None => messages.push(prompt),
            }
        }
        for id in self.prompts.keys().filter(|id| !current.contains_key(*id)) {
            messages.push(json!({"method":"serverRequest/resolved","params":{"threadId":conversation,"requestId":id}}));
        }
        Ok((current, messages))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::ActorId;
    fn state() -> Projection {
        let cursor: ReplayCursor =
            serde_json::from_value(json!({"conversation_id":"conversation","sequence":"0"}))
                .unwrap();
        Projection::new(&View {
            peer: Peer {
                client: ActorId::new("client").unwrap(),
                stream: ActorId::new("stream").unwrap(),
            },
            cursor: cursor.clone(),
            snapshot_cursor: cursor,
            snapshot_revision: Counter::new(1),
            active_turn_id: None,
        })
        .unwrap()
    }
    fn prompt(id: &str) -> Value {
        json!({"id":id,"method":"item/tool/requestUserInput","params":{"threadId":"conversation","questions":[]}})
    }
    #[test]
    fn consumed_events_may_lead_the_last_rendered_snapshot() {
        let state = state();
        let peer = Peer {
            client: ActorId::new("client").unwrap(),
            stream: ActorId::new("stream").unwrap(),
        };
        let mut view = state.view(peer);
        let mut cursor = (*view.cursor).clone();
        cursor.sequence = Counter::new(10);
        view.cursor = ReplayCursor::new(cursor).unwrap();
        let state = Projection::new(&view).unwrap();
        assert_eq!(state.cursor.sequence.get(), 10);
        assert_eq!(state.snapshot_cursor.sequence.get(), 0);
    }
    #[test]
    fn persisted_view_roundtrip_preserves_snapshot_cas_identity() {
        let state = state();
        let peer = Peer {
            client: ActorId::new("client").unwrap(),
            stream: ActorId::new("stream").unwrap(),
        };
        let mut view = state.view(peer);
        assert!(state.matches(&view));
        view.snapshot_revision = Counter::new(2);
        assert!(!state.matches(&view));
    }
    #[test]
    fn prompt_replay_is_idempotent_and_removal_only_resolves_presentation() {
        let mut state = state();
        let conversation = state.cursor.conversation_id.clone();
        let (prompts, messages) = state
            .reconcile(&conversation, vec![prompt("question")])
            .unwrap();
        assert_eq!(messages.len(), 1);
        state.prompts = prompts;
        let (_, messages) = state
            .reconcile(&conversation, vec![prompt("question")])
            .unwrap();
        assert!(messages.is_empty());
        let (prompts, messages) = state.reconcile(&conversation, vec![]).unwrap();
        assert!(prompts.is_empty());
        assert_eq!(
            messages,
            vec![
                json!({"method":"serverRequest/resolved","params":{"threadId":"conversation","requestId":"question"}})
            ]
        );
    }
    #[test]
    fn resolved_request_identity_cannot_be_reissued_with_changed_payload() {
        let mut state = state();
        let conversation = state.cursor.conversation_id.clone();
        state
            .seen_prompts
            .insert("question".into(), prompt("question"));
        let (_, messages) = state
            .reconcile(&conversation, vec![prompt("question")])
            .unwrap();
        assert!(messages.is_empty());
        let mut changed = prompt("question");
        changed["params"]["questions"] = json!(["replacement"]);
        assert!(state.reconcile(&conversation, vec![changed]).is_err());
    }
    #[test]
    fn changed_duplicate_or_foreign_prompt_cannot_replace_pending_request() {
        let mut state = state();
        state.prompts.insert("question".into(), prompt("question"));
        let conversation = state.cursor.conversation_id.clone();
        let mut changed = prompt("question");
        changed["params"]["questions"] = json!(["changed"]);
        assert!(state.reconcile(&conversation, vec![changed]).is_err());
        assert!(
            state
                .reconcile(&conversation, vec![prompt("question"), prompt("question")])
                .is_err()
        );
        let mut foreign = prompt("other");
        foreign["params"]["threadId"] = json!("foreign");
        assert!(state.reconcile(&conversation, vec![foreign]).is_err());
        assert_eq!(state.prompts["question"], prompt("question"));
    }
}
