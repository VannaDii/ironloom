//! Durable relay state transitions; database transactions own serialization and generation fences.
use super::projection::Projection;
use ironloom_core::{ActorId, ConversationId, Counter};
use ironloom_native::relay::{Outbound, Payload, Peer, RelayError, frames};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Transport {
    pub cursor: Option<String>,
    pub streams: Vec<Stream>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stream {
    pub client: ActorId,
    pub stream: ActorId,
    pub inbound: Option<Counter>,
    pub issued: Counter,
    pub outbound: Vec<Message>,
    pub views: Vec<Projection>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Message {
    sequence: Counter,
    first_segment: Option<Counter>,
    payload: Payload,
    conversations: Vec<ConversationId>,
}
impl Transport {
    pub fn stream(&mut self, peer: &Peer) -> Result<&mut Stream, RelayError> {
        self.streams
            .iter_mut()
            .find(|stream| stream.client == peer.client && stream.stream == peer.stream)
            .ok_or(RelayError::Authentication)
    }
    pub fn peer(
        &mut self,
        client: ActorId,
        stream: Option<ActorId>,
        initialize: bool,
    ) -> Result<Peer, RelayError> {
        let stream = if let Some(stream) = stream {
            let peer = Peer {
                client: client.clone(),
                stream: stream.clone(),
            };
            if self.stream(&peer).is_ok() {
                return Ok(peer);
            }
            if !initialize {
                return Err(RelayError::Authentication);
            }
            stream
        } else {
            if !initialize {
                return Err(RelayError::Protocol);
            }
            let mut existing = self.streams.iter().filter(|stream| stream.client == client);
            if let Some(stream) = existing.next() {
                if existing.next().is_some() {
                    return Err(RelayError::Protocol);
                }
                return Ok(Peer {
                    client,
                    stream: stream.stream.clone(),
                });
            }
            ActorId::new(uuid::Uuid::new_v4().to_string()).map_err(|_| RelayError::Unavailable)?
        };
        self.streams.push(Stream {
            client: client.clone(),
            stream: stream.clone(),
            inbound: None,
            issued: Counter::new(0),
            outbound: Vec::new(),
            views: Vec::new(),
        });
        Ok(Peer { client, stream })
    }
}
impl Stream {
    pub fn consumed(&mut self, sequence: Option<Counter>) -> bool {
        if let Some(sequence) = sequence {
            if self.inbound.is_some_and(|previous| sequence < previous) {
                return false;
            }
            self.inbound = Some(sequence);
        }
        true
    }
    pub fn peer(&self) -> Peer {
        Peer {
            client: self.client.clone(),
            stream: self.stream.clone(),
        }
    }
    pub fn enqueue(
        &mut self,
        payload: Payload,
        conversations: Vec<ConversationId>,
    ) -> Result<Outbound, RelayError> {
        let sequence = Counter::new(
            self.issued
                .get()
                .checked_add(1)
                .ok_or(RelayError::Unavailable)?,
        );
        let outbound = Outbound {
            peer: self.peer(),
            sequence,
            first_segment: None,
            payload: payload.clone(),
            conversations: conversations.clone(),
        };
        // Validate protocol bounds before consuming a sequence or persisting any payload.
        frames(&outbound)?;
        self.outbound.push(Message {
            sequence,
            first_segment: None,
            payload,
            conversations,
        });
        self.issued = sequence;
        Ok(outbound)
    }
    pub fn detach(&mut self, conversation: &ConversationId) {
        self.views
            .retain(|view| &view.cursor.conversation_id != conversation);
        self.outbound
            .retain(|message| !message.conversations.contains(conversation));
    }
    pub fn replay(&self) -> Vec<Outbound> {
        self.outbound
            .iter()
            .map(|message| message.outbound(self.peer()))
            .collect()
    }
    pub fn acknowledge(
        &mut self,
        sequence: Counter,
        segment: Option<Counter>,
    ) -> Result<(), RelayError> {
        if sequence.get() == 0 || sequence > self.issued {
            return Err(RelayError::Protocol);
        }
        let first_segment = if let Some(segment) = segment {
            if let Some(message) = self
                .outbound
                .iter()
                .find(|message| message.sequence == sequence)
            {
                let mut outbound = message.outbound(self.peer());
                outbound.first_segment = None;
                let count = frames(&outbound)?.len() as u64;
                if count <= 1 || segment.get() >= count {
                    return Err(RelayError::Protocol);
                }
                if segment.get() + 1 < count {
                    Some(Counter::new(segment.get() + 1))
                } else {
                    None
                }
            } else {
                // An already fully acknowledged sequence cannot be resurrected by an old chunk ack.
                return Ok(());
            }
        } else {
            None
        };
        self.outbound.retain(|message| {
            message.sequence > sequence || message.sequence == sequence && first_segment.is_some()
        });
        if let Some(first) = first_segment {
            let message = self
                .outbound
                .iter_mut()
                .find(|message| message.sequence == sequence)
                .ok_or(RelayError::Unavailable)?;
            message.first_segment =
                Some(message.first_segment.unwrap_or(Counter::new(0)).max(first));
        }
        Ok(())
    }
}
impl Message {
    fn outbound(&self, peer: Peer) -> Outbound {
        Outbound {
            peer,
            sequence: self.sequence,
            first_segment: self.first_segment,
            payload: self.payload.clone(),
            conversations: self.conversations.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn state() -> (Transport, Peer) {
        let mut state = Transport::default();
        let peer = state
            .peer(ActorId::new("client").unwrap(), None, true)
            .unwrap();
        (state, peer)
    }
    #[test]
    fn reconnect_preserves_sequences_and_partial_ack_does_not_rewind() {
        let (mut state, peer) = state();
        let stream = state.stream(&peer).unwrap();
        stream
            .enqueue(
                Payload::Pong {
                    status: "active".into(),
                },
                vec![],
            )
            .unwrap();
        stream
            .enqueue(
                Payload::ServerMessage {
                    message: json!({"text":"x".repeat(400_000)}),
                },
                vec![],
            )
            .unwrap();
        stream
            .acknowledge(Counter::new(2), Some(Counter::new(1)))
            .unwrap();
        let mut restored: Transport =
            serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let stream = restored.stream(&peer).unwrap();
        stream
            .acknowledge(Counter::new(2), Some(Counter::new(0)))
            .unwrap();
        let output = stream.replay();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].sequence.get(), 2);
        assert_eq!(output[0].first_segment.unwrap().get(), 2);
        stream
            .acknowledge(Counter::new(2), Some(Counter::new(3)))
            .unwrap();
        assert!(stream.replay().is_empty());
        stream
            .acknowledge(Counter::new(2), Some(Counter::new(0)))
            .unwrap();
        assert!(stream.replay().is_empty());
    }
    #[test]
    fn replayed_input_cannot_rewind_consumed_frontier_or_cursor() {
        let (mut state, peer) = state();
        assert!(state.stream(&peer).unwrap().consumed(Some(Counter::new(7))));
        assert!(!state.stream(&peer).unwrap().consumed(Some(Counter::new(6))));
        assert_eq!(state.stream(&peer).unwrap().inbound.unwrap().get(), 7);
        assert!(state.stream(&peer).unwrap().consumed(None));
        assert_eq!(state.stream(&peer).unwrap().inbound.unwrap().get(), 7);
    }
    #[test]
    fn revoked_conversation_delivery_is_retired_without_rewinding_other_sequences() {
        let (mut state, peer) = state();
        let stream = state.stream(&peer).unwrap();
        let revoked = ConversationId::new("revoked").unwrap();
        let allowed = ConversationId::new("allowed").unwrap();
        stream
            .enqueue(
                Payload::Pong {
                    status: "active".into(),
                },
                vec![revoked.clone()],
            )
            .unwrap();
        let retained = stream
            .enqueue(
                Payload::Pong {
                    status: "active".into(),
                },
                vec![allowed],
            )
            .unwrap();
        stream.detach(&revoked);
        assert_eq!(stream.replay().len(), 1);
        assert_eq!(stream.replay()[0].sequence, retained.sequence);
        let next = stream
            .enqueue(
                Payload::Pong {
                    status: "active".into(),
                },
                vec![],
            )
            .unwrap();
        assert_eq!(next.sequence.get(), 3);
    }
    #[test]
    fn malformed_ack_never_trims_durable_output() {
        let (mut state, peer) = state();
        let stream = state.stream(&peer).unwrap();
        stream
            .enqueue(
                Payload::Pong {
                    status: "active".into(),
                },
                vec![],
            )
            .unwrap();
        assert!(stream.acknowledge(Counter::new(2), None).is_err());
        assert!(
            stream
                .acknowledge(Counter::new(1), Some(Counter::new(0)))
                .is_err()
        );
        assert_eq!(stream.replay().len(), 1);
    }
    #[test]
    fn current_protocol_initializes_exact_provided_stream_without_resetting_replay_frontier() {
        let mut state = Transport::default();
        let client = ActorId::new("client").unwrap();
        let first = state
            .peer(client.clone(), Some(ActorId::new("first").unwrap()), true)
            .unwrap();
        state
            .stream(&first)
            .unwrap()
            .consumed(Some(Counter::new(7)));
        let next = state
            .peer(client.clone(), Some(ActorId::new("next").unwrap()), true)
            .unwrap();
        assert_eq!(next.stream.as_str(), "next");
        assert!(state.stream(&next).unwrap().inbound.is_none());
        assert_eq!(
            state
                .peer(client.clone(), Some(first.stream.clone()), true)
                .unwrap(),
            first
        );
        assert_eq!(state.stream(&first).unwrap().inbound.unwrap().get(), 7);
        assert!(state.peer(client, None, true).is_err());
    }
    #[test]
    fn unknown_stream_and_uninitialized_client_fail_closed() {
        let (mut state, peer) = state();
        assert!(
            state
                .peer(
                    peer.client.clone(),
                    Some(ActorId::new("foreign").unwrap()),
                    false
                )
                .is_err()
        );
        assert!(
            state
                .peer(ActorId::new("other").unwrap(), None, false)
                .is_err()
        );
        assert_eq!(state.peer(peer.client.clone(), None, true).unwrap(), peer);
    }
}
