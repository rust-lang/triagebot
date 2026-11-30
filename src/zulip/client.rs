//! This module implements parts of the Zulip REST API that we use
//! Documentation: https://zulip.com/api/send-message

use crate::zulip::Recipient;
use crate::zulip::api::{
    MessageApiResponse, ZulipChannel, ZulipChannelData, ZulipUser, ZulipUsers,
};
use anyhow::Context;
use reqwest::{Client, Method, RequestBuilder, Response};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use std::env;
use std::sync::OnceLock;

#[derive(Clone)]
pub struct ZulipClient {
    client: Client,
    instance_url: String,
    bot_email: String,
    // The token is loaded lazily, to avoid requiring the API token if Zulip APIs are not
    // actually accessed.
    bot_api_token: OnceLock<SecretString>,
}

impl ZulipClient {
    pub fn new_from_env() -> Self {
        let instance_url =
            env::var("ZULIP_URL").unwrap_or("https://rust-lang.zulipchat.com".into());
        let bot_email = env::var("ZULIP_BOT_EMAIL")
            .unwrap_or("triage-rust-lang-bot@rust-lang.zulipchat.com".into());
        Self::new(instance_url, bot_email)
    }

    pub fn new(instance_url: String, bot_email: String) -> Self {
        let client = Client::new();
        Self {
            client,
            instance_url,
            bot_email,
            bot_api_token: OnceLock::new(),
        }
    }

    pub fn instance_url(&self) -> &str {
        &self.instance_url
    }

    // Taken from https://github.com/kobzol/team/blob/0f68ffc8b0d438d88ef4573deb54446d57e1eae6/src/api/zulip.rs#L45
    pub(crate) async fn get_zulip_users(&self) -> anyhow::Result<Vec<ZulipUser>> {
        let resp = self.make_request(Method::GET, "users").send().await?;
        deserialize_response::<ZulipUsers>(resp)
            .await
            .map(|users| users.members)
    }

    pub(crate) async fn send_message<'a>(
        &self,
        recipient: Recipient<'a>,
        content: &'a str,
    ) -> anyhow::Result<MessageApiResponse> {
        #[derive(serde::Serialize)]
        struct SerializedApi<'a> {
            #[serde(rename = "type")]
            type_: &'static str,
            to: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            topic: Option<&'a str>,
            content: &'a str,
        }

        let response = self
            .make_request(Method::POST, "messages")
            .form(&SerializedApi {
                type_: match recipient {
                    Recipient::Stream { .. } => "stream",
                    Recipient::DirectMessage { .. } => "direct",
                },
                to: match recipient {
                    Recipient::Stream { id, .. } => id.to_string(),
                    // Zulip requires us to send a "list of numbers" when sending DMs
                    // (see https://zulip.com/api/send-message).
                    // So we have to send for example `to=[1]`.
                    // However, the serde-urlencoded crate, which is used by `reqwest`'s form
                    // method, does not support serializing sequences as struct values.
                    // So we have to "pre-serialize" it into a string, so that it can be sent, and
                    // Zulip interprets it as a list of numbers.
                    Recipient::DirectMessage { id, .. } => format!("[{id}]"),
                },
                topic: match recipient {
                    Recipient::Stream { topic, .. } => Some(topic),
                    Recipient::DirectMessage { .. } => None,
                },
                content,
            })
            .send()
            .await
            .context("fail sending Zulip message")?;

        deserialize_response::<MessageApiResponse>(response).await
    }

    pub(crate) async fn update_message<'a>(
        &self,
        message_id: u64,
        topic: Option<&'a str>,
        propagate_mode: Option<&'a str>,
        content: Option<&'a str>,
    ) -> anyhow::Result<()> {
        #[derive(serde::Serialize)]
        struct SerializedApi<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            topic: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            propagate_mode: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            content: Option<&'a str>,
        }

        let resp = self
            .make_request(Method::PATCH, &format!("messages/{message_id}"))
            .form(&SerializedApi {
                topic,
                propagate_mode,
                content,
            })
            .send()
            .await
            .context("failed to send Zulip API Update Message")?;

        let status = resp.status();

        if !status.is_success() {
            let body = resp
                .text()
                .await
                .context("fail receiving Zulip API response (when updating the message)")?;

            anyhow::bail!(body)
        }

        Ok(())
    }

    pub(crate) async fn add_reaction(
        &self,
        message_id: u64,
        emoji_name: &str,
    ) -> anyhow::Result<()> {
        #[derive(serde::Serialize)]
        struct AddReaction<'a> {
            message_id: u64,
            emoji_name: &'a str,
        }

        let resp = self
            .make_request(Method::POST, &format!("messages/{message_id}/reactions"))
            .form(&AddReaction {
                message_id,
                emoji_name,
            })
            .send()
            .await
            .context("failed to add reaction to a Zulip message")?;

        let status = resp.status();

        if !status.is_success() {
            let body = resp
                .text()
                .await
                .context("fail receiving Zulip API response (when adding a reaction)")?;

            anyhow::bail!(body)
        }

        Ok(())
    }

    /// Retrieve a stream (channel) from its ID
    /// https://zulip.com/api/get-stream-by-id
    pub async fn get_zulip_channel_by_id(
        &self,
        stream_id: u64,
    ) -> anyhow::Result<ZulipChannelData> {
        let resp = self
            .make_request(Method::GET, &format!("streams/{stream_id}"))
            .send()
            .await?;
        deserialize_response::<ZulipChannel>(resp)
            .await
            .map(|channel| channel.stream)
    }

    fn make_request(&self, method: Method, url: &str) -> RequestBuilder {
        let api_token = self.get_api_token();
        self.client
            .request(method, format!("{}/api/v1/{url}", self.instance_url))
            .basic_auth(&self.bot_email, Some(api_token.expose_secret()))
    }

    fn get_api_token(&self) -> &SecretString {
        self.bot_api_token.get_or_init(|| {
            env::var("ZULIP_API_TOKEN")
                .expect("ZULIP_API_TOKEN is missing")
                .into()
        })
    }

    // https://zulip.com/api/update-message#parameter-topic
    pub(crate) async fn resolve_topic(
        &self,
        message_id: u64,
        message_topic: &str,
    ) -> anyhow::Result<()> {
        #[derive(serde::Serialize)]
        struct ResolveTopic<'a> {
            topic: &'a str,
            propagate_mode: &'a str,
            send_notification_to_old_thread: bool,
            send_notification_to_new_thread: bool,
        }

        let topic = format_resolved_topic(message_topic);
        // Zulip returns a BAD_REQUEST error if attempting to set the same title for a topic
        // so in this case just return
        if topic == message_topic {
            return Ok(());
        }

        let resp = self
            .make_request(Method::PATCH, &format!("messages/{message_id}"))
            .form(&ResolveTopic {
                topic: &topic,
                propagate_mode: "change_all",
                send_notification_to_old_thread: false,
                send_notification_to_new_thread: false,
            })
            .send()
            .await
            .context("failed to add resolve Zulip topic")?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp
                .text()
                .await
                .context("fail receiving Zulip API response (when resolving topic)")?;
            anyhow::bail!(body)
        }

        Ok(())
    }
}

fn format_resolved_topic(message_topic: &str) -> String {
    // Ensure at most one "✔" at the beginning of the topic title
    let mut topic = message_topic
        .trim_start_matches("✔")
        .trim()
        .replacen("", "✔ ", 1);
    // Maximum 60, minus the elipsis
    let mut chars = topic.char_indices().skip(60 - 1);
    if let Some((len, _)) = chars.next()
        && chars.next().is_some()
    {
        topic = format!("{}…", &topic[..len]);
    }
    topic.to_string()
}

async fn deserialize_response<T>(response: Response) -> anyhow::Result<T>
where
    T: DeserializeOwned,
{
    let status = response.status();

    if status.is_success() {
        Ok(response.json::<T>().await.with_context(|| {
            anyhow::anyhow!(
                "Failed to deserialize value of type {}",
                std::any::type_name::<T>()
            )
        })?)
    } else {
        let body = response.text().await.context("Zulip API request failed")?;
        Err(anyhow::anyhow!(body))
    }
}

#[cfg(test)]
mod tests {
    use crate::zulip::client::format_resolved_topic;

    #[test]
    fn test_zulip_topic_resolved() {
        assert_eq!(
            "✔ Resolve this topic",
            format_resolved_topic("Resolve this topic")
        );
        assert_eq!(
            "✔ A very long text which is over sixty characters long - wh…",
            format_resolved_topic(
                "A very long text which is over sixty characters long - why do you ask? Ask Zulip, I reply!"
            )
        );
        assert_eq!(
            "✔ Topic resolved",
            format_resolved_topic("✔ Topic resolved")
        );
        assert_eq!(
            "✔ What happened!!!",
            format_resolved_topic("✔✔✔✔✔ What happened!!!")
        );
    }
}
