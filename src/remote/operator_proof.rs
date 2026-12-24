use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

const MAX_PROOF_LIFETIME_SECONDS: u64 = 30;
const MAX_ID_BYTES: usize = 128;
const MAX_DELIVERY_ID_BYTES: usize = 256;
const MAX_TEXT_BYTES: usize = 64 * 1024;

// What an operator asks the coordinator to do. The action is signed, so a proof minted
// for one operation cannot be replayed as another, and the role it names is the
// operator's: the worker proof is a different format with a different context string,
// so neither can be presented as the other.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Submit,
    Status,
    Reply,
}

impl Action {
    fn tag(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Status => "status",
            Self::Reply => "reply",
        }
    }
}

// Admit one task for the operator's project, keyed by the caller's durable delivery id.
// The agent is optional; the store resolves it from the project or the operator's
// settings exactly as the hosted `serve task create` caller does.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submit {
    pub project: String,
    pub intent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub delivery_id: String,
}

// Read one task the operator owns. This is the only read-only action, so a coordinator
// serves it without creating a store or a settings file.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Status {
    pub task_id: String,
}

// Record the operator's words in one of their task's threads, keyed by the caller's
// durable reply id: a retry under the same id and body lands once.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    pub task_id: String,
    pub thread_id: String,
    pub reply_id: String,
    pub body: String,
}

// The action-specific payload, bound into the signature field by field. The payload is
// the authenticated request: the coordinator executes what the proof carries, so a
// changed body in transit is a payload the signature does not name and is refused
// before any store is opened or written.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Payload {
    Submit(Submit),
    Status(Status),
    Reply(Reply),
}

impl Payload {
    pub(crate) fn action(&self) -> Action {
        match self {
            Self::Submit(_) => Action::Submit,
            Self::Status(_) => Action::Status,
            Self::Reply(_) => Action::Reply,
        }
    }

    // Read-only actions are served without creating the settings or the task store, so
    // asking for one cannot leave anything behind.
    pub(crate) fn is_read_only(&self) -> bool {
        matches!(self, Self::Status(_))
    }

    fn valid(&self) -> bool {
        match self {
            Self::Submit(submit) => {
                valid_id(&submit.project)
                    && submit.agent.as_deref().is_none_or(valid_id)
                    && valid_text(&submit.intent)
                    && valid_delivery_id(&submit.delivery_id)
            }
            Self::Status(status) => valid_id(&status.task_id),
            Self::Reply(reply) => {
                valid_id(&reply.task_id)
                    && valid_id(&reply.thread_id)
                    && valid_id(&reply.reply_id)
                    && valid_text(&reply.body)
            }
        }
    }
}

// One signed operator request. The signature covers the action, the audience the
// coordinator must be, the operator's own identity, the expiry and every field of the
// payload, so a proof is bound to exactly one request against exactly one coordinator.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof {
    audience: EndpointId,
    operator: EndpointId,
    expires_at: u64,
    payload: Payload,
    signature: Signature,
}

impl Proof {
    pub(crate) fn sign(
        key: &SecretKey,
        audience: EndpointId,
        payload: Payload,
        now: u64,
    ) -> Option<Self> {
        if !payload.valid() {
            return None;
        }
        let operator = key.public();
        let expires_at = now.checked_add(MAX_PROOF_LIFETIME_SECONDS)?;
        let signature = key.sign(&signing_bytes(audience, operator, expires_at, &payload));
        Some(Self {
            audience,
            operator,
            expires_at,
            payload,
            signature,
        })
    }

    pub(crate) fn payload(&self) -> &Payload {
        &self.payload
    }

    // The operator identity this proof authenticates against the coordinator it was
    // addressed to, or nothing. `now` is the coordinator's clock: a proof outside its
    // short window is expired whichever side is wrong, so a captured request has no
    // second life.
    pub(crate) fn authenticate(
        &self,
        expected_audience: EndpointId,
        now: u64,
    ) -> Option<EndpointId> {
        if self.audience != expected_audience
            || self.expires_at <= now
            || self.expires_at - now > MAX_PROOF_LIFETIME_SECONDS
            || !self.payload.valid()
        {
            return None;
        }
        self.operator
            .verify(
                &signing_bytes(self.audience, self.operator, self.expires_at, &self.payload),
                &self.signature,
            )
            .ok()
            .map(|()| self.operator)
    }
}

fn push_field(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

fn signing_bytes(
    audience: EndpointId,
    operator: EndpointId,
    expires_at: u64,
    payload: &Payload,
) -> Vec<u8> {
    let mut bytes = format!(
        "altitude-https-operator:v1\n{}\n{audience}\n{operator}\n{expires_at}",
        payload.action().tag()
    )
    .into_bytes();
    match payload {
        Payload::Submit(submit) => {
            push_field(&mut bytes, &submit.project);
            push_field(&mut bytes, &submit.intent);
            match &submit.agent {
                Some(agent) => {
                    bytes.push(1);
                    push_field(&mut bytes, agent);
                }
                None => bytes.push(0),
            }
            push_field(&mut bytes, &submit.delivery_id);
        }
        Payload::Status(status) => push_field(&mut bytes, &status.task_id),
        Payload::Reply(reply) => {
            push_field(&mut bytes, &reply.task_id);
            push_field(&mut bytes, &reply.thread_id);
            push_field(&mut bytes, &reply.reply_id);
            push_field(&mut bytes, &reply.body);
        }
    }
    bytes
}

// A task id, thread id, reply id, project or agent name: short, non-empty and made of
// printable ASCII, so it can be named in a log line or a URL segment without escaping.
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_delivery_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_DELIVERY_ID_BYTES
        && value.trim() == value
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

// The operator's own words: any UTF-8 they can type, bounded so a web request cannot
// carry an unbounded body into the task log.
fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TEXT_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinator() -> SecretKey {
        SecretKey::generate()
    }

    fn now() -> u64 {
        1_700_000_000
    }

    fn submit() -> Payload {
        Payload::Submit(Submit {
            project: "example".into(),
            intent: "do the thing".into(),
            agent: Some("pi".into()),
            delivery_id: "delivery-1".into(),
        })
    }

    #[test]
    fn a_proof_names_one_action_and_only_its_own_coordinator() {
        let key = SecretKey::generate();
        let audience = coordinator();
        let proof = Proof::sign(&key, audience.public(), submit(), now()).unwrap();
        assert_eq!(proof.payload().action(), Action::Submit);
        assert_eq!(
            proof.authenticate(audience.public(), now()),
            Some(key.public())
        );
        // Another coordinator's audience is not this proof's.
        assert_eq!(
            proof.authenticate(SecretKey::generate().public(), now()),
            None
        );
        // The window is short and closed at both ends.
        assert_eq!(proof.authenticate(audience.public(), now() + 30), None);
        assert_eq!(proof.authenticate(audience.public(), now() + 31), None);
        // A clock ahead of the coordinator's by more than the window is not trusted
        // either: the window is two-sided.
        assert_eq!(proof.authenticate(audience.public(), 0), None);
    }

    #[test]
    fn every_payload_field_is_signed() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let proof = Proof::sign(&key, audience, submit(), now()).unwrap();
        for changed in [
            Payload::Submit(Submit {
                project: "other".into(),
                ..submit_submit()
            }),
            Payload::Submit(Submit {
                intent: "do another thing".into(),
                ..submit_submit()
            }),
            Payload::Submit(Submit {
                agent: None,
                ..submit_submit()
            }),
            Payload::Submit(Submit {
                agent: Some("claude".into()),
                ..submit_submit()
            }),
            Payload::Submit(Submit {
                delivery_id: "delivery-2".into(),
                ..submit_submit()
            }),
        ] {
            assert_ne!(
                signing_bytes(audience, key.public(), proof.expires_at, &changed),
                signing_bytes(audience, key.public(), proof.expires_at, &submit()),
            );
        }
    }

    fn submit_submit() -> Submit {
        match submit() {
            Payload::Submit(submit) => submit,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_worker_signature_is_not_an_operator_proof() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let worker_bytes = format!("altitude-https-worker:v1\nregister\n{audience}");
        let operator = Proof {
            audience,
            operator: key.public(),
            expires_at: now() + 30,
            payload: submit(),
            signature: key.sign(worker_bytes.as_bytes()),
        };
        assert_eq!(operator.authenticate(audience, now()), None);
    }

    #[test]
    fn a_payload_for_another_action_cannot_borrow_a_signature() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let signed = Proof::sign(&key, audience, submit(), now())
            .unwrap()
            .signature;
        let borrowed = Proof {
            audience,
            operator: key.public(),
            expires_at: now() + 30,
            payload: Payload::Status(Status {
                task_id: "task-1".into(),
            }),
            signature: signed,
        };
        assert_eq!(borrowed.authenticate(audience, now()), None);
    }

    #[test]
    fn malformed_payloads_are_not_signed_at_all() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        for invalid in [
            Payload::Submit(Submit {
                project: "".into(),
                ..submit_submit()
            }),
            Payload::Submit(Submit {
                delivery_id: " spaced ".into(),
                ..submit_submit()
            }),
            Payload::Status(Status {
                task_id: "not graphic!".into(),
            }),
            Payload::Reply(Reply {
                task_id: "task".into(),
                thread_id: "thread".into(),
                reply_id: "reply".into(),
                body: "".into(),
            }),
            Payload::Reply(Reply {
                task_id: "task".into(),
                thread_id: "thread".into(),
                reply_id: "reply".into(),
                body: "x".repeat(MAX_TEXT_BYTES + 1),
            }),
        ] {
            assert!(Proof::sign(&key, audience, invalid, now()).is_none());
        }
    }
}
