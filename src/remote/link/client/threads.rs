use super::*;

// A reply's transport can fail after the host wrote it and before the answer got back.
// The same command, and so the same reply id, is sent again a bounded number of times;
// the host recognises what already landed rather than writing it twice.
const REPLY_SEND_ATTEMPTS: usize = 3;

impl LinkClient {
    async fn thread(
        &self,
        peer: impl Into<EndpointAddr>,
        command: ThreadCommand,
    ) -> LinkResult<()> {
        match self.say(peer, &LinkRequest::Thread { command }).await? {
            LinkResponse::Accepted => Ok(()),
            LinkResponse::Rejected { reason } => Err(reason.into()),
            other => Err(format!("unexpected answer: {other:?}").into()),
        }
    }

    pub async fn express_input(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        body: &str,
    ) -> LinkResult<()> {
        match self
            .say(
                peer,
                &LinkRequest::Input {
                    task_id: task_id.into(),
                    body: body.into(),
                },
            )
            .await?
        {
            LinkResponse::Accepted => Ok(()),
            LinkResponse::Rejected { reason } => Err(reason.into()),
            other => Err(format!("unexpected answer: {other:?}").into()),
        }
    }

    // One reply is one action: the id is minted here and reused across the bounded
    // retries below, while a fresh call is a new reply. A lost response retried under
    // the same id lands once. A peer too old to carry the field gets the same command
    // it always did, and no idempotency is promised across it.
    pub async fn reply_in_thread(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> LinkResult<()> {
        let peer = peer.into();
        let request = LinkRequest::Thread {
            command: ThreadCommand::Reply {
                task_id: task_id.into(),
                thread_id: thread_id.into(),
                body: body.into(),
                reply_id: Some(uuid::Uuid::new_v4().to_string()),
            },
        };
        let mut last_error = None;
        for _ in 0..REPLY_SEND_ATTEMPTS {
            match self.say(peer.clone(), &request).await {
                Ok(LinkResponse::Accepted) => return Ok(()),
                // A refusal is the host's answer, not a lost connection: the same words
                // will get the same answer, so it is not retried.
                Ok(LinkResponse::Rejected { reason }) => return Err(reason.into()),
                Ok(other) => return Err(format!("unexpected answer: {other:?}").into()),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.expect("the loop runs at least once"))
    }

    pub async fn resolve_thread(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        thread_id: &str,
    ) -> LinkResult<()> {
        self.thread(
            peer,
            ThreadCommand::Resolve {
                task_id: task_id.into(),
                thread_id: thread_id.into(),
            },
        )
        .await
    }

    pub async fn reopen_thread(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        thread_id: &str,
    ) -> LinkResult<()> {
        self.thread(
            peer,
            ThreadCommand::Reopen {
                task_id: task_id.into(),
                thread_id: thread_id.into(),
            },
        )
        .await
    }

    pub async fn accept_review(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        thread_id: &str,
    ) -> LinkResult<()> {
        self.thread(
            peer,
            ThreadCommand::Accept {
                task_id: task_id.into(),
                thread_id: thread_id.into(),
            },
        )
        .await
    }
    pub async fn put_config(
        &self,
        peer: impl Into<EndpointAddr>,
        bytes: &[u8],
        takes_tracker: bool,
    ) -> LinkResult<ConfigPush> {
        let request = LinkRequest::PutConfig {
            hash: BlobHash::of(bytes),
            len: bytes.len() as u64,
            takes_tracker,
        };
        match self.say_with_body(peer, &request, bytes).await? {
            LinkResponse::Configured => Ok(ConfigPush::Stored),
            LinkResponse::TrackerLinkedElsewhere {
                provider,
                display_name,
            } => Ok(ConfigPush::TrackerLinkedElsewhere {
                provider,
                display_name,
            }),
            LinkResponse::Rejected { reason } => Err(reason.into()),
            other => Err(format!("unexpected answer: {other:?}").into()),
        }
    }
}
