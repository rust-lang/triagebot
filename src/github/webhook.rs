use std::{fmt, sync::Arc};

use anyhow::Context;
use axum::{extract::State, response::IntoResponse};
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use hyper::HeaderMap;
use hyper::StatusCode;
use sha2::Sha256;
use tracing as log;
use tracing::debug;

pub(crate) mod event;

use crate::db::issue_data::IssueData;
use crate::github::{PullRequestDetails, ReportedContentClassifiers};
use crate::handlers::HandlerError;
use crate::interactions::{COMMAND_ERRORS_KEY, CommandError, CommandErrorState, ErrorComment};
use event::*;

/// The name of a webhook event.
#[derive(Debug)]
enum EventName {
    /// Pull request activity.
    ///
    /// This gets translated to [`github::Event::Issue`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#pull_request>
    PullRequest,
    /// Pull request review activity.
    ///
    /// This gets translated to [`github::Event::IssueComment`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#pull_request_review>
    PullRequestReview,
    /// A comment on a pull request review.
    ///
    /// This gets translated to [`github::Event::IssueComment`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#pull_request_review_comment>
    PullRequestReviewComment,
    /// An issue or PR comment.
    ///
    /// This gets translated to [`github::Event::IssueComment`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#issue_comment>
    IssueComment,
    /// Issue activity.
    ///
    /// This gets translated to [`github::Event::Issue`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#issues>
    Issue,
    /// One or more commits are pushed to a repository branch or tag.
    ///
    /// This gets translated to [`github::Event::Push`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#push>
    Push,
    /// A Git branch or tag is created.
    ///
    /// This gets translated to [`github::Event::Create`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#create>
    Create,
    /// A user was banned/unbanned from an organization.
    ///
    /// This gets translated to [`github::Event::OrgBlock`] when sent to a handler.
    ///
    /// <https://docs.github.com/en/webhooks/webhook-events-and-payloads#org_block>
    OrgBlock,
    /// All other unhandled webhooks.
    Other,
}

impl std::str::FromStr for EventName {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<EventName, Self::Err> {
        Ok(match s {
            "pull_request_review" => EventName::PullRequestReview,
            "pull_request_review_comment" => EventName::PullRequestReviewComment,
            "issue_comment" => EventName::IssueComment,
            "pull_request" => EventName::PullRequest,
            "issues" => EventName::Issue,
            "push" => EventName::Push,
            "create" => EventName::Create,
            "org_block" => EventName::OrgBlock,
            _ => EventName::Other,
        })
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                EventName::PullRequestReview => "pull_request_review",
                EventName::PullRequestReviewComment => "pull_request_review_comment",
                EventName::IssueComment => "issue_comment",
                EventName::Issue => "issues",
                EventName::PullRequest => "pull_request",
                EventName::Push => "push",
                EventName::Create => "create",
                EventName::OrgBlock => "org_block",
                EventName::Other => "other",
            }
        )
    }
}

fn deserialize_payload<T: serde::de::DeserializeOwned>(v: &str) -> anyhow::Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(v);
    let res: Result<T, _> = serde_path_to_error::deserialize(&mut deserializer);
    match res {
        Ok(r) => Ok(r),
        Err(e) => Err(anyhow::anyhow!("webhook payload: {v}").context(e)),
    }
}

pub async fn webhook(
    headers: HeaderMap,
    State(ctx): State<Arc<crate::handlers::Context>>,
    body: Bytes,
) -> axum::response::Response {
    // Extract X-GitHub-Event header
    let Some(ev) = headers.get("X-GitHub-Event") else {
        tracing::error!("X-GitHub-Event header must be set");
        return (StatusCode::BAD_REQUEST, "X-GitHub-Event header must be set").into_response();
    };
    let Ok(ev) = ev.to_str() else {
        tracing::error!("X-GitHub-Event header must be UTF-8 encoded");
        return (
            StatusCode::BAD_REQUEST,
            "X-GitHub-Event header must be UTF-8 encoded",
        )
            .into_response();
    };
    let Ok(event) = ev.parse::<EventName>();

    debug!("event={event}");

    // Extract X-Hub-Signature-256 header
    let Some(sig) = headers.get("X-Hub-Signature-256") else {
        tracing::error!("X-Hub-Signature-256 header must be set");
        return (
            StatusCode::BAD_REQUEST,
            "X-Hub-Signature-256 header must be set",
        )
            .into_response();
    };
    let Ok(signature) = sig.to_str() else {
        tracing::error!("X-Hub-Signature-256 header must be UTF-8 encoded");
        return (
            StatusCode::BAD_REQUEST,
            "X-Hub-Signature-256 header must be UTF-8 encoded",
        )
            .into_response();
    };

    debug!("signature={signature}");

    // Check signature on body
    if let Err(err) = check_payload_signed(signature, &body) {
        tracing::error!("check_payload_signed: {err}");
        return (StatusCode::FORBIDDEN, "Wrong signature").into_response();
    }

    let Ok(payload) = str::from_utf8(&body) else {
        tracing::error!("payload not utf-8");
        return (StatusCode::BAD_REQUEST, "Payload must be UTF-8").into_response();
    };

    match process_payload(event, payload, &ctx).await {
        Ok(true) => ("processed request",).into_response(),
        Ok(false) => ("ignored request",).into_response(),
        Err(err) => {
            tracing::error!("{err:?}");
            let body = format!("request failed: {err:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
        }
    }
}

async fn process_payload(
    event: EventName,
    payload: &str,
    ctx: &crate::handlers::Context,
) -> anyhow::Result<bool> {
    let event = match event {
        EventName::PullRequestReview => {
            let mut payload = deserialize_payload::<PullRequestReviewEvent>(payload)
                .context("failed to deserialize to PullRequestReviewEvent")?;

            log::info!("handling pull request review comment {payload:?}");
            payload.pull_request.pull_request = Some(PullRequestDetails::new());

            // Treat pull request review comments exactly like pull request
            // comments.
            Event::IssueComment(IssueCommentEvent {
                action: match payload.action {
                    PullRequestReviewAction::Submitted => IssueCommentAction::Created,
                    PullRequestReviewAction::Edited => IssueCommentAction::Edited,
                    PullRequestReviewAction::Dismissed => IssueCommentAction::Deleted,
                },
                changes: payload.changes,
                issue: payload.pull_request,
                comment: payload.review,
                repository: payload.repository,
            })
        }
        EventName::PullRequestReviewComment => {
            let mut payload = deserialize_payload::<PullRequestReviewComment>(payload)
                .context("failed to deserialize to PullRequestReviewComment")?;

            payload.issue.pull_request = Some(PullRequestDetails::new());

            log::info!("handling pull request review comment {payload:?}");

            // Treat pull request review comments exactly like pull request
            // review comments.
            Event::IssueComment(IssueCommentEvent {
                action: payload.action,
                changes: payload.changes,
                issue: payload.issue,
                comment: payload.comment,
                repository: payload.repository,
            })
        }
        EventName::IssueComment => {
            let payload = deserialize_payload::<IssueCommentEvent>(payload)
                .context("failed to deserialize IssueCommentEvent")?;

            log::info!("handling issue comment {payload:?}");

            Event::IssueComment(payload)
        }
        EventName::Issue | EventName::PullRequest => {
            let mut payload = deserialize_payload::<IssuesEvent>(payload)
                .context("failed to deserialize IssuesEvent")?;

            if matches!(event, EventName::PullRequest) {
                payload.issue.pull_request = Some(PullRequestDetails::new());
            }

            log::info!("handling issue event {payload:?}");

            Event::Issue(payload)
        }
        EventName::Push => {
            let payload = deserialize_payload::<PushEvent>(payload)
                .context("failed to deserialize to PushEvent")?;

            log::info!("handling push event {payload:?}");

            Event::Push(payload)
        }
        EventName::Create => {
            let payload = deserialize_payload::<CreateEvent>(payload)
                .context("failed to deserialize to CreateEvent")?;

            log::info!("handling create event {payload:?}");

            Event::Create(payload)
        }
        EventName::OrgBlock => {
            // OrgBlock events are organization-level and don't have a repository,
            // so we handle them separately from other events.
            let payload = deserialize_payload::<OrgBlockEvent>(payload)
                .context("failed to deserialize to OrgBlockEvent")?;

            log::info!("handling org_block event {payload:?}");

            if let Err(err) = crate::handlers::report_user_bans::handle(ctx, &payload).await {
                log::error!("user_block handler failed: {err:?}");
                return Err(anyhow::anyhow!("handling failed, error logged"));
            }
            return Ok(true);
        }
        // Other events need not be handled
        EventName::Other => {
            return Ok(false);
        }
    };
    let errors = crate::handlers::handle(ctx, &event).await;
    let mut other_error = false;
    let mut message = String::new();
    for err in errors {
        match err {
            HandlerError::Message(msg) => {
                if !message.is_empty() {
                    message.push_str("\n\n");
                }
                message.push_str(&msg);
            }
            HandlerError::Other(err) => {
                log::error!("handling event failed: {err:?}");
                other_error = true;
            }
        }
    }
    let mut posted_error = None;
    if !message.is_empty() {
        log::info!("user error: {}", message);
        if let Some(issue) = event.issue() {
            posted_error = Some(ErrorComment::new(issue, &message).post(&ctx.github).await?);
        }
    }

    if let Some(issue) = event.issue() {
        let source_comment_id = match &event {
            Event::IssueComment(e) => Some(e.comment.id),
            Event::Issue(_) => None,
            Event::Push(_) | Event::Create(_) => None,
        };

        let is_edit = matches!(
            &event,
            Event::IssueComment(IssueCommentEvent {
                action: IssueCommentAction::Edited,
                ..
            }) | Event::Issue(IssuesEvent {
                action: IssuesAction::Edited,
                ..
            })
        );
        let label_command_error = is_label_command_error(&message);

        if is_edit || label_command_error {
            let mut db = ctx.db.get().await;
            let mut state: IssueData<'_, CommandErrorState> =
                IssueData::load(&mut db, issue, COMMAND_ERRORS_KEY).await?;

            if is_edit
                && let Some(previous_node_id) = state
                    .data
                    .find(source_comment_id)
                    .map(|previous| previous.error_comment_node_id().to_owned())
            {
                let resolved = label_error_resolved(ctx, &event, issue).await?;
                // Hide only after the label command is valid, or when a new label error replaces the old one.
                if resolved || label_command_error {
                    if let Err(err) = issue
                        .hide_comment(
                            &ctx.github,
                            &previous_node_id,
                            ReportedContentClassifiers::Resolved,
                        )
                        .await
                    {
                        log::error!("failed to hide resolved label error comment: {err:?}");
                        if resolved {
                            issue
                                .post_comment(
                                    &ctx.github,
                                    "Unable to hide the previous error comment, but the unknown label issue was resolved.",
                                )
                                .await?;
                        } else {
                            return Err(err);
                        }
                    }
                    state.data.remove(source_comment_id);
                }
            }

            if label_command_error && let Some(comment) = posted_error {
                state
                    .data
                    .push(CommandError::new(source_comment_id, comment.node_id));
            }

            state.save().await?;
        }
    }
    if other_error {
        Err(anyhow::anyhow!("handling failed, error logged"))
    } else {
        Ok(true)
    }
}

fn is_label_command_error(message: &str) -> bool {
    message.contains("Unknown labels:") || message.contains("can only be set by Rust team members")
}

fn label_allowed_for_user(label: &str, allow_unauthenticated: &[String], is_member: bool) -> bool {
    if is_member {
        return true;
    }

    let mut matched = false;
    for pattern in allow_unauthenticated {
        let (pattern, inverse) = if let Some(pat) = pattern.strip_prefix('!') {
            (pat, true)
        } else {
            (pattern.as_str(), false)
        };
        let Ok(glob) = globset::GlobBuilder::new(pattern)
            .case_insensitive(true)
            .build()
        else {
            continue;
        };
        if glob.compile_matcher().is_match(label) {
            if inverse {
                return false;
            }
            matched = true;
        }
    }
    matched
}

async fn label_error_resolved(
    ctx: &crate::handlers::Context,
    event: &Event,
    issue: &crate::github::Issue,
) -> anyhow::Result<bool> {
    let Some(body) = event.comment_body() else {
        return Ok(false);
    };

    let aliases = vec![ctx.username.as_str(), "triagebot", "rust-triage"];
    let commands: Vec<_> = parser::command::Input::new(body, aliases).collect();
    let config = crate::config::get(&ctx.github, event.repo()).await.ok();
    let relabel = config.as_ref().and_then(|config| config.relabel.as_ref());
    let is_member = ctx
        .team
        .is_team_member(&event.user().login)
        .await
        .unwrap_or(false);

    let mut saw_added_label = false;
    for command in commands {
        match command {
            parser::command::Command::Relabel(Ok(input)) => {
                let input = if let Some(relabel) = relabel {
                    relabel.retrieve_command_from_alias(input)
                } else {
                    input
                };
                for delta in input.0 {
                    if let parser::command::relabel::LabelDelta::Add(label) = delta {
                        saw_added_label = true;
                        if let Some(relabel) = relabel
                            && !label_allowed_for_user(
                                &label,
                                &relabel.allow_unauthenticated,
                                is_member,
                            )
                        {
                            return Ok(false);
                        }
                        if !issue.repository().has_label(&ctx.github, &label).await? {
                            return Ok(false);
                        }
                    }
                }
            }
            parser::command::Command::Relabel(Err(_)) => return Ok(false),
            _ => {}
        }
    }

    Ok(saw_added_label)
}

#[derive(Debug)]
struct SignedPayloadError;

impl fmt::Display for SignedPayloadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "failed to validate payload")
    }
}

impl std::error::Error for SignedPayloadError {}

fn check_payload_signed(signature: &str, payload: &[u8]) -> Result<(), SignedPayloadError> {
    let signature = signature
        .strip_prefix("sha256=")
        .ok_or(SignedPayloadError)?;
    let signature = match hex::decode(signature) {
        Ok(e) => e,
        Err(e) => {
            tracing::trace!("hex decode failed for {signature:?}: {e:?}");
            return Err(SignedPayloadError);
        }
    };

    // although the env var name suggests a single webhook secret passed in,
    // for the sake of easing some operational tasks, internally we support
    // a comma-separated list of them.
    let gh_webhook_secrets =
        std::env::var("GITHUB_WEBHOOK_SECRET").expect("Missing GITHUB_WEBHOOK_SECRET");
    assert!(!gh_webhook_secrets.trim().is_empty());

    for secret in gh_webhook_secrets.split(',') {
        let secret = secret.trim();
        assert!(!secret.is_empty());
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();

        mac.update(payload);
        if mac.verify_slice(&signature).is_ok() {
            return Ok(());
        }
    }

    Err(SignedPayloadError)
}
