use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

const MAX_PROOF_LIFETIME_SECONDS: u64 = 30;
const MAX_ID_BYTES: usize = 128;
const MAX_DELIVERY_ID_BYTES: usize = 256;
const MAX_TEXT_BYTES: usize = 64 * 1024;

// ------------------------------------------------------------------ status (v1)

// The read-only status proof exactly as v1 shipped it: a top-level task id and the
// `task_status` signing context. `/operator/status` and `serve once`'s `operator_status`
// request keep this shape, so an existing adapter is not migrated by surprise.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatusProof {
    audience: EndpointId,
    operator: EndpointId,
    task_id: String,
    expires_at: u64,
    signature: Signature,
}

impl StatusProof {
    pub(crate) fn sign(
        key: &SecretKey,
        audience: EndpointId,
        task_id: &str,
        now: u64,
    ) -> Option<Self> {
        if !valid_id(task_id) {
            return None;
        }
        let operator = key.public();
        let expires_at = now.checked_add(MAX_PROOF_LIFETIME_SECONDS)?;
        let signature = key.sign(&status_bytes(audience, operator, expires_at, task_id));
        Some(Self {
            audience,
            operator,
            task_id: task_id.into(),
            expires_at,
            signature,
        })
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn authenticate(
        &self,
        expected_audience: EndpointId,
        now: u64,
    ) -> Option<EndpointId> {
        if self.audience != expected_audience
            || !fresh(self.expires_at, now)
            || !valid_id(&self.task_id)
        {
            return None;
        }
        self.operator
            .verify(
                &status_bytes(self.audience, self.operator, self.expires_at, &self.task_id),
                &self.signature,
            )
            .ok()
            .map(|()| self.operator)
    }
}

fn status_bytes(
    audience: EndpointId,
    operator: EndpointId,
    expires_at: u64,
    task_id: &str,
) -> Vec<u8> {
    format!(
        "altitude-https-operator:v1\ntask_status\n{audience}\n{operator}\n{expires_at}\n{task_id}"
    )
    .into_bytes()
}

// ------------------------------------------------------------------ actions (v2)

// What an operator asks the coordinator to do. The action is signed, so a proof minted
// for one operation cannot be replayed as another, and the context string is v2: a v1
// status proof is a different format and is never accepted here. The worker proof is a
// third format with its own context and role, so neither can be presented as the other.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Task,
    Submit,
    Reply,
    Accept,
}

impl Action {
    fn tag(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Submit => "submit",
            Self::Reply => "reply",
            Self::Accept => "accept",
        }
    }
}

// Read one owned task with the thread it is waiting on. This is the enriched successor
// to the v1 status read, under a new request type and proof, so v1 is untouched.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Task {
    pub task_id: String,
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

// Accept one of the operator's own review threads: the terminal control operation. The
// reply id is not part of it; the thread id and the owner are the whole identity, and a
// retry after acceptance is answered as already accepted.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Accept {
    pub task_id: String,
    pub thread_id: String,
}

// The action-specific payload, bound into the signature field by field. The payload is
// the authenticated request: the coordinator executes what the proof carries, so a
// changed body in transit is a payload the signature does not name and is refused
// before any store is opened or written.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Payload {
    Task(Task),
    Submit(Submit),
    Reply(Reply),
    Accept(Accept),
}

impl Payload {
    pub(crate) fn action(&self) -> Action {
        match self {
            Self::Task(_) => Action::Task,
            Self::Submit(_) => Action::Submit,
            Self::Reply(_) => Action::Reply,
            Self::Accept(_) => Action::Accept,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Task(task) => valid_id(&task.task_id),
            Self::Submit(submit) => {
                valid_id(&submit.project)
                    && submit.agent.as_deref().is_none_or(valid_id)
                    && valid_text(&submit.intent)
                    && valid_delivery_id(&submit.delivery_id)
            }
            Self::Reply(reply) => {
                valid_id(&reply.task_id)
                    && valid_id(&reply.thread_id)
                    && valid_id(&reply.reply_id)
                    && valid_text(&reply.body)
            }
            Self::Accept(accept) => valid_id(&accept.task_id) && valid_id(&accept.thread_id),
        }
    }
}

// One signed operator action. The signature covers the action, the audience the
// coordinator must be, the operator's own identity, the expiry and every field of the
// payload, so a proof is bound to exactly one request against exactly one coordinator.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionProof {
    audience: EndpointId,
    operator: EndpointId,
    expires_at: u64,
    payload: Payload,
    signature: Signature,
}

impl ActionProof {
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
        let signature = key.sign(&action_bytes(audience, operator, expires_at, &payload));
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
            || !fresh(self.expires_at, now)
            || !self.payload.valid()
        {
            return None;
        }
        self.operator
            .verify(
                &action_bytes(self.audience, self.operator, self.expires_at, &self.payload),
                &self.signature,
            )
            .ok()
            .map(|()| self.operator)
    }
}

// The window is two-sided and short: a captured proof has no second life, and a client
// whose clock is ahead of the coordinator's by more than the window is not trusted.
fn fresh(expires_at: u64, now: u64) -> bool {
    expires_at > now && expires_at - now <= MAX_PROOF_LIFETIME_SECONDS
}

fn push_field(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

fn action_bytes(
    audience: EndpointId,
    operator: EndpointId,
    expires_at: u64,
    payload: &Payload,
) -> Vec<u8> {
    let mut bytes = format!(
        "altitude-https-operator:v2\n{}\n{audience}\n{operator}\n{expires_at}",
        payload.action().tag()
    )
    .into_bytes();
    match payload {
        Payload::Task(task) => push_field(&mut bytes, &task.task_id),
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
        Payload::Reply(reply) => {
            push_field(&mut bytes, &reply.task_id);
            push_field(&mut bytes, &reply.thread_id);
            push_field(&mut bytes, &reply.reply_id);
            push_field(&mut bytes, &reply.body);
        }
        Payload::Accept(accept) => {
            push_field(&mut bytes, &accept.task_id);
            push_field(&mut bytes, &accept.thread_id);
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

    fn submit_payload() -> Submit {
        match submit() {
            Payload::Submit(submit) => submit,
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_v1_status_proof_keeps_its_original_wire_and_context() {
        let key = SecretKey::generate();
        let audience = coordinator();
        let proof = StatusProof::sign(&key, audience.public(), "task-1", now()).unwrap();
        assert_eq!(proof.task_id(), "task-1");
        assert_eq!(
            proof.authenticate(audience.public(), now()),
            Some(key.public())
        );
        // The signature is exactly the v1 statement, byte for byte.
        assert_eq!(
            status_bytes(audience.public(), key.public(), now() + 30, "task-1"),
            format!(
                "altitude-https-operator:v1\ntask_status\n{}\n{}\n{}\ntask-1",
                audience.public(),
                key.public(),
                now() + 30
            )
            .into_bytes()
        );
        let json = serde_json::to_value(&proof).unwrap();
        assert_eq!(json["task_id"], "task-1");
        assert!(json.get("payload").is_none());
    }

    #[test]
    fn an_action_proof_names_one_action_and_one_coordinator() {
        let key = SecretKey::generate();
        let audience = coordinator();
        let proof = ActionProof::sign(&key, audience.public(), submit(), now()).unwrap();
        assert_eq!(proof.payload().action(), Action::Submit);
        assert_eq!(
            proof.authenticate(audience.public(), now()),
            Some(key.public())
        );
        assert_eq!(
            proof.authenticate(SecretKey::generate().public(), now()),
            None
        );
        // The two-sided, short window.
        assert_eq!(proof.authenticate(audience.public(), now() + 30), None);
        assert_eq!(proof.authenticate(audience.public(), now() + 31), None);
        assert_eq!(proof.authenticate(audience.public(), 0), None);
    }

    #[test]
    fn every_payload_field_is_signed() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let proof = ActionProof::sign(&key, audience, submit(), now()).unwrap();
        for changed in [
            Payload::Submit(Submit {
                project: "other".into(),
                ..submit_payload()
            }),
            Payload::Submit(Submit {
                intent: "do another thing".into(),
                ..submit_payload()
            }),
            Payload::Submit(Submit {
                agent: None,
                ..submit_payload()
            }),
            Payload::Submit(Submit {
                agent: Some("claude".into()),
                ..submit_payload()
            }),
            Payload::Submit(Submit {
                delivery_id: "delivery-2".into(),
                ..submit_payload()
            }),
        ] {
            assert_ne!(
                action_bytes(audience, key.public(), proof.expires_at, &changed),
                action_bytes(audience, key.public(), proof.expires_at, &submit()),
            );
        }
    }

    #[test]
    fn a_v1_status_signature_is_not_a_v2_action_proof() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        // The same fields, signed under the other context string, must not verify.
        let borrowed = ActionProof {
            audience,
            operator: key.public(),
            expires_at: now() + 30,
            payload: Payload::Task(Task {
                task_id: "task-1".into(),
            }),
            signature: key.sign(&status_bytes(audience, key.public(), now() + 30, "task-1")),
        };
        assert_eq!(borrowed.authenticate(audience, now()), None);
    }

    #[test]
    fn a_worker_signature_is_not_an_operator_proof() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let worker_bytes = format!("altitude-https-worker:v1\nregister\n{audience}");
        let operator = ActionProof {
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
        let signed = ActionProof::sign(&key, audience, submit(), now())
            .unwrap()
            .signature;
        let borrowed = ActionProof {
            audience,
            operator: key.public(),
            expires_at: now() + 30,
            payload: Payload::Task(Task {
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
                ..submit_payload()
            }),
            Payload::Submit(Submit {
                delivery_id: " spaced ".into(),
                ..submit_payload()
            }),
            Payload::Task(Task {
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
            Payload::Accept(Accept {
                task_id: "task".into(),
                thread_id: "".into(),
            }),
        ] {
            assert!(ActionProof::sign(&key, audience, invalid, now()).is_none());
        }
    }
}
