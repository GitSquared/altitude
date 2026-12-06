use super::*;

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

    // One reply is one action: the id is minted here, and the command is sent once.
    // This client never resends a reply whose fate it does not know, because an older
    // host deserializes the command while ignoring the field and would write the reply
    // twice. A caller that can retry the same action — an external one with its own
    // event id — supplies that id through `ThreadCommand::Reply` and reuses it, and a
    // new host recognises what already landed.
    pub async fn reply_in_thread(
        &self,
        peer: impl Into<EndpointAddr>,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> LinkResult<()> {
        self.thread(
            peer,
            ThreadCommand::Reply {
                task_id: task_id.into(),
                thread_id: thread_id.into(),
                body: body.into(),
                reply_id: Some(uuid::Uuid::new_v4().to_string()),
            },
        )
        .await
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
