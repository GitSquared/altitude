use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::task::checkpoint::CheckpointTransfer;

const MAX_PROOF_LIFETIME_SECONDS: u64 = 30;
const MAX_ID_BYTES: usize = 128;
const MAX_DELIVERY_ID_BYTES: usize = 256;
const MAX_TEXT_BYTES: usize = 64 * 1024;

// ------------------------------------------------------------------ status (v1)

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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    List,
    Task,
    Threads,
    Submit,
    Reply,
    Accept,
    Takeover,
    TakeoverConfirm,
}

impl Action {
    fn tag(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Task => "task",
            Self::Threads => "threads",
            Self::Submit => "submit",
            Self::Reply => "reply",
            Self::Accept => "accept",
            Self::Takeover => "takeover",
            Self::TakeoverConfirm => "takeover_confirm",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Task {
    pub task_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submit {
    pub project: String,
    pub intent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub delivery_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    pub task_id: String,
    pub thread_id: String,
    pub reply_id: String,
    pub body: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Accept {
    pub task_id: String,
    pub thread_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Takeover {
    pub task_id: String,
    pub transfer_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TakeoverConfirm {
    pub task_id: String,
    pub transfer_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TakeoverCheckpoint {
    pub reference: String,
    pub max_expanded_bytes: u64,
    pub transfer: CheckpointTransfer,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Payload {
    List,
    Task(Task),
    Threads(Task),
    Submit(Submit),
    Reply(Reply),
    Accept(Accept),
    Takeover(Takeover),
    TakeoverConfirm(TakeoverConfirm),
}

impl Payload {
    pub(crate) fn action(&self) -> Action {
        match self {
            Self::List => Action::List,
            Self::Task(_) => Action::Task,
            Self::Threads(_) => Action::Threads,
            Self::Submit(_) => Action::Submit,
            Self::Reply(_) => Action::Reply,
            Self::Accept(_) => Action::Accept,
            Self::Takeover(_) => Action::Takeover,
            Self::TakeoverConfirm(_) => Action::TakeoverConfirm,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::List => true,
            Self::Task(task) | Self::Threads(task) => valid_id(&task.task_id),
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
            Self::Takeover(takeover) => {
                valid_id(&takeover.task_id) && valid_transfer_id(&takeover.transfer_id)
            }
            Self::TakeoverConfirm(confirm) => {
                valid_id(&confirm.task_id) && valid_transfer_id(&confirm.transfer_id)
            }
        }
    }
}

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
        Payload::List => {}
        Payload::Task(task) | Payload::Threads(task) => push_field(&mut bytes, &task.task_id),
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
        Payload::Takeover(takeover) => {
            push_field(&mut bytes, &takeover.task_id);
            push_field(&mut bytes, &takeover.transfer_id);
        }
        Payload::TakeoverConfirm(confirm) => {
            push_field(&mut bytes, &confirm.task_id);
            push_field(&mut bytes, &confirm.transfer_id);
        }
    }
    bytes
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_transfer_id(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|parsed| parsed.to_string() == value)
}

fn valid_delivery_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_DELIVERY_ID_BYTES
        && value.trim() == value
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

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
    fn list_and_threads_payloads_are_bound_to_their_actions_and_ids() {
        let key = SecretKey::generate();
        let audience = coordinator().public();
        let list = ActionProof::sign(&key, audience, Payload::List, now()).unwrap();
        assert_eq!(list.payload().action(), Action::List);
        assert_eq!(list.authenticate(audience, now()), Some(key.public()));
        let threads = ActionProof::sign(
            &key,
            audience,
            Payload::Threads(Task {
                task_id: "task-1".into(),
            }),
            now(),
        )
        .unwrap();
        assert_eq!(threads.payload().action(), Action::Threads);
        let changed = Payload::Threads(Task {
            task_id: "task-2".into(),
        });
        assert_ne!(
            action_bytes(audience, key.public(), threads.expires_at, &changed),
            action_bytes(
                audience,
                key.public(),
                threads.expires_at,
                threads.payload()
            )
        );
        assert!(ActionProof::sign(&key, audience, Payload::List, now()).is_some());
        assert!(
            ActionProof::sign(
                &key,
                audience,
                Payload::Threads(Task {
                    task_id: String::new()
                }),
                now()
            )
            .is_none()
        );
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
