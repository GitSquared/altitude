use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

const MAX_PROOF_LIFETIME_SECONDS: u64 = 30;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof {
    audience: EndpointId,
    operator: EndpointId,
    task_id: String,
    expires_at: u64,
    signature: Signature,
}

impl Proof {
    pub(crate) fn sign(
        key: &SecretKey,
        audience: EndpointId,
        task_id: &str,
        now: u64,
    ) -> Option<Self> {
        if !valid_task_id(task_id) {
            return None;
        }
        let operator = key.public();
        let expires_at = now.checked_add(MAX_PROOF_LIFETIME_SECONDS)?;
        let signature = key.sign(&signing_bytes(audience, operator, expires_at, task_id));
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

    fn signing_bytes(&self) -> Vec<u8> {
        signing_bytes(self.audience, self.operator, self.expires_at, &self.task_id)
    }

    pub(crate) fn authenticate(
        &self,
        expected_audience: EndpointId,
        now: u64,
    ) -> Option<EndpointId> {
        if self.audience != expected_audience
            || self.expires_at <= now
            || self.expires_at - now > MAX_PROOF_LIFETIME_SECONDS
            || !valid_task_id(&self.task_id)
        {
            return None;
        }
        self.operator
            .verify(&self.signing_bytes(), &self.signature)
            .ok()
            .map(|()| self.operator)
    }
}

fn valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 128
        && task_id.bytes().all(|byte| byte.is_ascii_graphic())
}

fn signing_bytes(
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
