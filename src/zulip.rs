pub mod api;
pub mod client;
mod commands;

use crate::db::review_prefs::{
    ReviewPreferences, RotationMode, get_review_prefs, get_review_prefs_batch,
    upsert_repo_review_prefs, upsert_team_review_prefs, upsert_user_review_prefs,
};
use crate::db::users::DbUser;
use crate::github::queries::user_comments_in_org::UserComment;
use crate::github::queries::user_prs::PullRequestState;
use crate::github::queries::user_prs::UserPullRequest;
use crate::github::{self, PullRequestNumber, Repository};
use crate::handlers::Context;
use crate::handlers::docs_update::docs_update;
use crate::handlers::goals;
use crate::handlers::pr_tracking::{ReviewerWorkqueue, get_assigned_prs};
use crate::interactions::ErrorComment;
use crate::utils::pluralize;
use crate::zulip::api::{MessageApiResponse, Recipient};
use crate::zulip::client::ZulipClient;
use crate::zulip::commands::{
    BackportChannelArgs, BackportVerbArgs, ChatCommand, IssuePrio, LookupCmd, StreamCommand,
    WorkqueueCmd, WorkqueueLimit, parse_cli,
};
use anyhow::{Context as _, format_err};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::IntoResponse;
use chrono::{DateTime, Duration, Utc};
use itertools::Itertools;
use regex::Regex;
use rust_team_data::v1::{People, Person, TeamKind, TeamMember, Teams};
use secrecy::{ExposeSecret, SecretString};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use subtle::ConstantTimeEq;
use tracing::log;

static RE_ISSUE_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#[0-9]*").unwrap());

fn get_text_backport_approved(
    channel: &BackportChannelArgs,
    verb: &BackportVerbArgs,
    team_name: &str,
    zulip_link: &str,
) -> String {
    format!(
        "{channel} backport {verb} as per {team_name} team [on Zulip]({zulip_link}). A backport PR will be authored by the release team at the end of the current development cycle. Backport labels are handled by them."
    )
}

fn get_text_backport_declined(
    channel: &BackportChannelArgs,
    verb: &BackportVerbArgs,
    team_name: &str,
    zulip_link: &str,
) -> String {
    format!("{channel} backport {verb} as per {team_name} team [on Zulip]({zulip_link}).")
}

#[derive(Debug, serde::Deserialize)]
pub struct Request {
    /// Markdown body of the sent message.
    data: String,

    /// Metadata about this request.
    message: Message,

    /// Authentication token. The same for all Zulip messages.
    token: SecretString,
}

// Zulip webhook payload: https://rust-lang.zulipchat.com/api/outgoing-webhook-payload
#[derive(Clone, Debug, serde::Deserialize)]
struct Message {
    id: u64,
    sender_id: u64,
    /// A unique ID for the set of users receiving the message (either a
    /// stream or group of users). Useful primarily for hashing.
    #[allow(unused)]
    recipient_id: u64,
    sender_full_name: String,
    /// The ID of the stream.
    ///
    /// `None` if it is a private message.
    stream_id: Option<u64>,
    /// The topic of the incoming message. Not the stream name.
    ///
    /// Not currently set for private messages (though Zulip may change this in
    /// the future if it adds topics to private messages).
    subject: Option<String>,
    /// The type of the message: stream or private.
    #[allow(unused)]
    #[serde(rename = "type")]
    type_: String,
}

impl Message {
    /// Creates a `Recipient` that will be addressed to the sender of this message.
    fn sender_to_recipient(&self) -> Recipient<'_> {
        match self.stream_id {
            Some(id) => Recipient::Stream {
                id,
                topic: self
                    .subject
                    .as_ref()
                    .expect("stream messages should have a topic"),
            },
            None => Recipient::DirectMessage { id: self.sender_id },
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Response {
    content: String,
}

/// Top-level handler for Zulip webhooks.
///
/// Returns a JSON response or a 400 with an error message.
pub async fn webhook(
    State(ctx): State<Arc<Context>>,
    req: Result<Json<Request>, JsonRejection>,
) -> axum::response::Response {
    let Json(req) = match req {
        Ok(req) => req,
        Err(rejection) => {
            tracing::error!(?rejection);
            return Json(Response {
                content: ErrorComment::markdown(
                    "unable to handle this Zulip request: invalid JSON input",
                )
                .expect("creating a error message without fail"),
            })
            .into_response();
        }
    };

    tracing::info!(?req);
    let response = process_zulip_request(ctx, req).await;
    tracing::info!(?response);

    match response {
        Ok(None) => Json(ResponseNotRequired {
            response_not_required: true,
        })
        .into_response(),
        Ok(Some(content)) => Json(Response { content }).into_response(),
        Err(err) => {
            // We are mixing network errors and "logic" error (like clap errors)
            // so don't return a 500. Long term we should decouple those.

            // Reply with a 200 and reply only with outermost error
            Json(Response {
                content: err.to_string(),
            })
            .into_response()
        }
    }
}

pub fn get_token_from_env() -> Result<SecretString, anyhow::Error> {
    #[expect(
        clippy::bind_instead_of_map,
        reason = "`.map_err` is suggested, but we don't really map the error"
    )]
    // ZULIP_WEBHOOK_SECRET is preferred, ZULIP_TOKEN is kept for retrocompatibility but will be deprecated
    std::env::var("ZULIP_WEBHOOK_SECRET")
        .or_else(|_| std::env::var("ZULIP_TOKEN"))
        .or_else(|_| {
            log::error!(
                "Cannot communicate with Zulip: neither ZULIP_WEBHOOK_SECRET or ZULIP_TOKEN are set."
            );
            Err(anyhow::anyhow!("Cannot communicate with Zulip."))
        })
        .map(|v| v.into())
}

/// Processes a Zulip webhook.
///
/// Returns a string of the response, or None if no response is needed.
async fn process_zulip_request(ctx: Arc<Context>, req: Request) -> anyhow::Result<Option<String>> {
    let expected_token = get_token_from_env()?;
    if !bool::from(
        req.token
            .expose_secret()
            .as_bytes()
            .ct_eq(expected_token.expose_secret().as_bytes()),
    ) {
        anyhow::bail!("Invalid authorization.");
    }

    // Zulip commands are only available to users in the team database
    let gh_id = match ctx.team.zulip_to_github_id(req.message.sender_id).await {
        Ok(Some(gh_id)) => gh_id,
        Ok(None) => {
            return Err(anyhow::anyhow!(
                "Unknown Zulip user. Please add `zulip-id = {}` to your file in \
                [rust-lang/team](https://github.com/rust-lang/team).",
                req.message.sender_id
            ));
        }
        Err(e) => anyhow::bail!("Failed to query team API: {e:?}"),
    };

    handle_command(ctx, gh_id, &req.data, &req.message).await
}

async fn handle_command<'a>(
    ctx: Arc<Context>,
    mut gh_id: u64,
    message: &'a str,
    message_data: &'a Message,
) -> anyhow::Result<Option<String>> {
    log::trace!("handling zulip message {:?}", message);

    // Missing stream means that this is a direct message
    if message_data.stream_id.is_none() {
        let mut words: Vec<&str> = message.split_whitespace().collect();

        // Parse impersonation
        let mut impersonated = false;
        #[expect(clippy::get_first, reason = "for symmetry with `get(1)`")]
        if let Some(&"as") = words.get(0) {
            if let Some(username) = words.get(1) {
                let impersonated_gh_id = ctx
                    .team
                    .get_gh_id_from_username(username)
                    .await
                    .context("getting ID of github user")?
                    .context("Can only authorize for other GitHub users.")?;

                // Impersonate => change actual gh_id
                if impersonated_gh_id != gh_id {
                    impersonated = true;
                    gh_id = impersonated_gh_id;
                }

                // Skip the first two arguments for the rest of CLI parsing
                words = words[2..].to_vec();
            } else {
                return Err(anyhow::anyhow!(
                    "Failed to parse command; expected `as <username> <command...>`."
                ));
            }
        }

        let cmd = parse_cli::<ChatCommand, _>(words.into_iter())?;
        let impersonation_mode = get_cmd_impersonation_mode(&cmd);
        if impersonated && matches!(impersonation_mode, ImpersonationMode::Disabled) {
            return Err(anyhow::anyhow!(
                "This command cannot be used with impersonation. Remove the `as <user>` prefix."
            ));
        }

        tracing::info!("command parsed to {cmd:?} (impersonated: {impersonated})");

        let output = match &cmd {
            ChatCommand::Whoami => whoami_cmd(&ctx, gh_id).await,
            ChatCommand::Lookup(cmd) => lookup_cmd(&ctx, cmd).await,
            ChatCommand::Unlock {
                organization,
                repo,
                id,
            } => unlock_cmd(&ctx, gh_id, organization, repo, *id).await,
            ChatCommand::Work(cmd) => workqueue_commands(&ctx, gh_id, cmd).await,
            ChatCommand::DocsUpdate => trigger_docs_update(ctx.clone(), message_data),
            ChatCommand::GoalsPingOwners => goals_ping_owners(ctx.clone(), message_data, gh_id)
                .await
                .map(Some),
            ChatCommand::UserInfo {
                username,
                organization,
            } => user_info_cmd(&ctx, gh_id, username, organization)
                .await
                .map(Some),
            ChatCommand::TeamStats { name, repo } => {
                let repo = normalize_repo(&ctx, repo).await?;
                team_status_cmd(&ctx, name, &repo).await
            }
        };

        let output = output?;

        // Let the impersonated person know about the impersonation if we should notify
        if impersonated && matches!(impersonation_mode, ImpersonationMode::Notify) {
            let impersonated_zulip_id =
                ctx.team.github_to_zulip_id(gh_id).await?.ok_or_else(|| {
                    anyhow::anyhow!("Zulip user for GitHub ID {gh_id} was not found")
                })?;
            let users = ctx.zulip.get_zulip_users().await?;
            let user = users
                .iter()
                .find(|m| m.user_id == impersonated_zulip_id)
                .ok_or_else(|| format_err!("Could not find Zulip user email."))?;

            let sender = &message_data.sender_full_name;
            let message = format!(
                "{sender} ran `{message}` on your behalf. Output:\n{}",
                output.as_deref().unwrap_or("<empty>")
            );

            MessageApiRequest {
                recipient: Recipient::DirectMessage { id: user.user_id },
                content: &message,
            }
            .send(&ctx.zulip)
            .await?;
        }

        Ok(output)
    } else {
        // We are in a stream, where someone wrote `@**triagebot** <command(s)>`
        //
        // Yet we need to process each lines separately as the command can only be
        // one line.
        for line in message.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();

            // Try to find the ping, continue to the next line if we don't find it here.
            let Some(cmd_index) = words.iter().position(|w| {
                *w == "@**triagebot**" || *w == "@**triagebot|261224**" || *w == "@**|261224**"
            }) else {
                continue;
            };

            // Skip @**triagebot**
            let cmd_index = cmd_index + 1;

            // Error on unexpected end-of-line
            if cmd_index >= words.len() {
                return Ok(Some(
                    "Error parsing command: unexpected end-of-line".to_string(),
                ));
            }

            let cmd = parse_cli::<StreamCommand, _>(words[cmd_index..].iter().copied())?;
            tracing::info!("command parsed to {cmd:?}");

            // Process the command and early return (we don't expect multi-commands in the
            // same message)
            return match cmd {
                StreamCommand::EndTopic => {
                    post_waiter(&ctx, message_data, WaitingMessage::end_topic())
                        .await
                        .map_err(|e| format_err!("Failed to await at this time: {e:?}"))
                }
                StreamCommand::EndMeeting => {
                    post_waiter(&ctx, message_data, WaitingMessage::end_meeting())
                        .await
                        .map_err(|e| format_err!("Failed to await at this time: {e:?}"))
                }
                StreamCommand::Read => {
                    post_waiter(&ctx, message_data, WaitingMessage::start_reading())
                        .await
                        .map_err(|e| format_err!("Failed to await at this time: {e:?}"))
                }
                StreamCommand::DocsUpdate => trigger_docs_update(ctx.clone(), message_data),
                StreamCommand::Backport {
                    verb,
                    channel,
                    pr_num,
                } => {
                    let _ =
                        match accept_decline_backport(&ctx, message_data, &verb, channel, pr_num)
                            .await
                        {
                            // give user feedback
                            Ok(_) => ctx.zulip.add_reaction(message_data.id, "check").await,
                            Err(err) => {
                                log::error!("Could not handle backport #{:?}: {:?}", pr_num, err);
                                ctx.zulip.add_reaction(message_data.id, "scream").await
                            }
                        };
                    Ok(None)
                }
                StreamCommand::UserInfo {
                    username,
                    organization,
                } => user_info_cmd(&ctx, gh_id, &username, &organization)
                    .await
                    .map(Some),
                StreamCommand::Lookup(cmd) => lookup_cmd(&ctx, &cmd).await,
                StreamCommand::AssignPriority { issue_num, prio } => {
                    let _ = match assign_issue_prio(&ctx, message_data, issue_num, prio).await {
                        // give user feedback
                        Ok(_) => {
                            // emoji reaction for the triagebot command
                            ctx.zulip.add_reaction(message_data.id, "check").await?;
                            // resolve the Zulip topic
                            if let Some(ref topic) = message_data.subject {
                                ctx.zulip.resolve_topic(message_data.id, &topic).await?;
                            } else {
                                log::warn!("Zulip topic has empty subject");
                            }
                        }
                        Err(err) => {
                            log::error!("Could not assign priority to #{:?}: {:?}", issue_num, err);
                            ctx.zulip.add_reaction(message_data.id, "scream").await?;
                        }
                    };
                    Ok(None)
                }
                StreamCommand::Unlock {
                    organization,
                    repo,
                    id,
                } => unlock_cmd(&ctx, gh_id, &organization, &repo, id).await,
                StreamCommand::Yank { krate, version } => {
                    yank_crate_cmd(&ctx, gh_id, &krate, &version, message_data).await
                }
                StreamCommand::Unyank { krate, version } => {
                    unyank_crate_cmd(&ctx, gh_id, &krate, &version, message_data).await
                }
            };
        }

        tracing::warn!("no command found, yet we were pinged, weird");
        Ok(Some("Unknown command".to_string()))
    }
}

async fn accept_decline_backport(
    ctx: &Context,
    message_data: &Message,
    verb: &BackportVerbArgs,
    channel: Option<BackportChannelArgs>,
    pr_num: Option<PullRequestNumber>,
) -> anyhow::Result<Option<String>> {
    let message = message_data.clone();
    let stream_id = message.stream_id.unwrap();
    // expected something like "#123456: beta-nominated"
    let subject = message.subject.unwrap();
    let zulip_client = &ctx.zulip;
    let zulip_stream = zulip_client.get_zulip_channel_by_id(stream_id).await?;
    // expected something like `t-{team_name}/foo` or `t-{team_name}`
    let team_name = &zulip_stream
        .name
        .rsplit_once('/')
        .map_or(&*zulip_stream.name, |s| s.0)
        .strip_prefix("t-")
        .unwrap_or_default();

    let mut pr_num = pr_num;
    let mut channel = channel.clone();

    // Parse the stream subject if the channel or the pr num are not provided
    if pr_num.is_none() || channel.is_none() {
        let (maybe_pr_num, maybe_channel) = subject
            .rsplit_once(':')
            .context("Could not parse a valid PR num")?;

        if pr_num.is_none() {
            pr_num = Some(
                maybe_pr_num
                    .strip_prefix('#')
                    .context("Could not parse a valid PR num")?
                    .parse::<u64>()
                    .context("Could not parse a valid PR num")?,
            );
        }

        if channel.is_none() {
            channel = Some(
                maybe_channel
                    .rsplit_once('-')
                    .map(|s| s.0.trim().try_into())
                    .expect("Could not parse a valid release channel")
                    .unwrap(),
            );
        }
    };

    let pr_num = pr_num.context("No PR number to apply to")?;
    let channel = channel.context("No channel to apply to")?;

    // Repository owner and name are hardcoded
    // This command is only used in this repository
    let repo_owner = std::env::var("MAIN_GH_REPO_OWNER").unwrap_or("rust-lang".to_string());
    let repo_name = std::env::var("MAIN_GH_REPO_NAME").unwrap_or("rust".to_string());

    let issue_repo = github::IssueRepository {
        organization: repo_owner.clone(),
        repository: repo_name.clone(),
    };

    let issue = ctx
        .github
        .pull_request(&issue_repo, pr_num)
        .await
        .context(format!(
            "Could not get #{} details (hint: maybe not a PR?)",
            pr_num
        ))?;

    let nominated = issue.labels.iter().any(|l| l.name.contains("-nominated"));
    if !nominated {
        return Ok(Some(format!(
            "Can't approve backport: #{} was not {} nominated",
            &pr_num, channel,
        )));
    }

    let zulip_link =
        crate::zulip::MessageApiRequest::new(stream_id, &subject, "").url(zulip_client);

    let (message_body, approve_backport) = match verb {
        BackportVerbArgs::Accept
        | BackportVerbArgs::Accepted
        | BackportVerbArgs::Approve
        | BackportVerbArgs::Approved => (
            get_text_backport_approved(&channel, &verb, team_name, &zulip_link),
            true,
        ),
        BackportVerbArgs::Decline | BackportVerbArgs::Declined => (
            get_text_backport_declined(&channel, &verb, team_name, &zulip_link),
            false,
        ),
    };

    // post a comment on GitHub
    issue
        .post_comment(&ctx.github, &message_body)
        .await
        .with_context(|| anyhow::anyhow!("unable to post comment on #{}", pr_num))?;

    // Add or remove backport labels
    if approve_backport {
        issue
            .add_labels(
                &ctx.github,
                vec![github::Label {
                    name: format!("{}-accepted", channel),
                }],
            )
            .await
            .context("failed to add labels to the issue")?;
    } else {
        issue
            .remove_labels(
                &ctx.github,
                vec![
                    github::Label {
                        name: format!("{}-nominated", channel),
                    },
                    github::Label {
                        name: format!("{}-accepted", channel),
                    },
                ],
            )
            .await
            .context("failed to remove labels from the issue")?;
    }

    Ok(None)
}

async fn assign_issue_prio(
    ctx: &Context,
    message_data: &Message,
    issue_num: Option<PullRequestNumber>,
    prio: IssuePrio,
) -> anyhow::Result<()> {
    let message = message_data.clone();
    let stream_id = message.stream_id.unwrap();
    let subject = message.subject.unwrap();
    let zulip_client = &ctx.zulip;

    // Repository owner and name are hardcoded
    // This command is only used in this repository
    let repo_owner = std::env::var("MAIN_GH_REPO_OWNER").unwrap_or("rust-lang".to_string());
    let repo_name = std::env::var("MAIN_GH_REPO_NAME").unwrap_or("rust".to_string());

    let repository = Repository {
        full_name: format!("{}/{}", repo_owner, repo_name),
        default_branch: "main".to_string(),
        fork: false,
        parent: None,
    };

    // Parse the Zulip topic subject if an issue num was not provided
    // Hopefully it is something like "#123456 Some text" or "✔ #123456 Some text"
    let mut issue_num: Option<u64> = issue_num;
    if issue_num.is_none() {
        issue_num = Some(
            RE_ISSUE_NUM
                .find(&subject)
                .expect("Cannot parse issue num")
                .as_str()
                .strip_prefix('#')
                .expect("Cannot parse issue num")
                .parse::<u64>()
                .expect("Cannot parse issue num"),
        );
    }
    let issue_num = issue_num.context("No issue number to apply to")?;

    // Ensure this is an issue and not a pull request
    let issue = repository
        .get_issue(&ctx.github, issue_num)
        .await
        .context(format!("Could not retrieve #{}", issue_num))?;
    if issue.pull_request.is_some() {
        anyhow::bail!(format!(
            "Error: #{} is a pull request (must be an issue)",
            issue_num
        ));
    }

    let zulip_link =
        crate::zulip::MessageApiRequest::new(stream_id, &subject, "").url(zulip_client);

    // Remove `I-prioritize` and all other P-* labels (if any)
    let labels_to_remove: Vec<github::Label> = [
        "I-prioritize".to_string(),
        "P-low".to_string(),
        "P-medium".to_string(),
        "P-high".to_string(),
        "P-critical".to_string(),
    ]
    .into_iter()
    .filter(|l| l != &format!("P-{}", prio))
    .map(|l| github::Label {
        name: l.to_string(),
    })
    .collect();
    issue
        .remove_labels(&ctx.github, labels_to_remove)
        .await
        .context("failed to remove labels from the issue")?;

    // if just removing priority, nothing else to do
    if prio == IssuePrio::None {
        return Ok(());
    }

    // post a comment on GitHub
    let message_body = format!(
        "Assigning P-{} (discussion on [Zulip]({zulip_link})).",
        prio
    );

    issue
        .post_comment(&ctx.github, &message_body)
        .await
        .with_context(|| anyhow::anyhow!("Unable to post comment on #{}", issue_num))?;

    // Add the specified priority label
    issue
        .add_labels(
            &ctx.github,
            vec![github::Label {
                name: format!("P-{}", prio),
            }],
        )
        .await
        .context(format!("failed to add labels to issue #{}", issue_num))?;

    Ok(())
}

/// Unlock a specific issue in our managed repos.
/// This command can only be used by team members.
async fn unlock_cmd(
    ctx: &Context,
    gh_id: u64,
    org: &str,
    repo: &str,
    issue_id: PullRequestNumber,
) -> anyhow::Result<Option<String>> {
    let gh_login = ctx
        .team
        .username_from_gh_id(gh_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Username for GitHub user {gh_id} not found"))?;

    if !ctx.team.is_team_member(&gh_login).await? {
        return Err(anyhow::anyhow!(
            "This command is only available to team members."
        ));
    }

    if ctx.team.repos().await?.repos.get(org).is_none() {
        return Err(anyhow::anyhow!(
            "Organization `{org}` is not managed by the team database."
        ));
    }

    let issue_repo = github::IssueRepository {
        organization: org.to_string(),
        repository: repo.to_string(),
    };

    let issue = ctx
        .github
        .issue(&issue_repo, issue_id)
        .await
        .context(format!("Could not get {issue_repo}#{issue_id} details"))?;

    issue.unlock(&ctx.github).await?;

    Ok(Some(format!(
        "Successfully unlocked {issue_repo}#{issue_id}!"
    )))
}

/// Output recent GitHub activity made by a given user (both globally and in a given organization).
/// This command can only be used by team members.
async fn user_info_cmd(
    ctx: &Context,
    gh_id: u64,
    username: &str,
    organization: &str,
) -> anyhow::Result<String> {
    const RECENT_COMMENTS_LIMIT: usize = 10;

    let gh_login = ctx
        .team
        .username_from_gh_id(gh_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Username for GitHub user {gh_id} not found"))?;
    if !ctx.team.is_team_member(&gh_login).await? {
        return Err(anyhow::anyhow!(
            "This command is only available to team members."
        ));
    }
    if ctx.team.repos().await?.repos.get(organization).is_none() {
        return Err(anyhow::anyhow!(
            "Organization `{organization}` is not managed by the team database."
        ));
    }

    let pr_limit = 100;
    let recent_days: u64 = 7;

    // Get username from input string
    let username = username
        .trim_end_matches('/')
        .rsplit_once('/')
        .map(|(_left, right)| right)
        .unwrap_or(username);

    // Load data concurrently to make the command faster
    let (user, user_prs, org_user_prs, user_repos) = futures::future::try_join4(
        ctx.github.user_info(username),
        ctx.github.recent_user_prs(username, pr_limit),
        ctx.github
            .recent_user_prs_in_org(username, organization, pr_limit),
        ctx.github.recent_user_repositories(username, 100),
    )
    .await?;

    let recent_date_cutoff = Utc::now() - Duration::days(recent_days as i64);

    let all_prs_stats = analyze_pr_stats(&user_prs, pr_limit, recent_days);
    let org_prs_stats = analyze_pr_stats(&org_user_prs, pr_limit, recent_days);

    let pr_orgs = all_prs_stats
        .recent_prs
        .iter()
        .map(|pr| pr.repo_owner.clone())
        .collect::<HashSet<_>>();
    let pr_repo_count = all_prs_stats
        .recent_prs
        .iter()
        .map(|pr| format!("{}/{}", pr.repo_owner, pr.repo_name))
        .collect::<HashSet<_>>()
        .len();
    let org_pr_count = pr_orgs.len();
    let opened_orgs = if org_pr_count > 0 {
        let mut orgs = pr_orgs.into_iter().collect::<Vec<_>>();
        orgs.sort();
        let orgs = orgs
            .into_iter()
            .take(10)
            .map(|org| format!("`{org}`"))
            .join(", ");
        format!(" ({orgs})")
    } else {
        String::new()
    };
    let mut open_prs = 0;
    let mut closed_prs = 0;
    let mut merged_prs = 0;
    for pr in &all_prs_stats.recent_prs {
        match pr.state {
            PullRequestState::Open => open_prs += 1,
            PullRequestState::Closed => closed_prs += 1,
            PullRequestState::Merged => merged_prs += 1,
        }
    }
    let mut org_open_prs = 0;
    let mut org_closed_prs = 0;
    let mut org_merged_prs = 0;
    for pr in &org_prs_stats.recent_prs {
        match pr.state {
            PullRequestState::Open => org_open_prs += 1,
            PullRequestState::Closed => org_closed_prs += 1,
            PullRequestState::Merged => org_merged_prs += 1,
        }
    }
    let recently_opened_repos = user_repos
        .iter()
        .filter(|repo| repo.created_at >= recent_date_cutoff)
        .collect::<Vec<_>>();
    let recent_forks = recently_opened_repos
        .iter()
        .filter(|repo| repo.fork)
        .count();

    let recent_contributions_days = Duration::days(90);
    let contributions = ctx
        .github
        .user_contributions_since(username, Utc::now() - recent_contributions_days)
        .await
        .context("Cannot load user contributions")?;

    fn rate(value: u64, days: u64) -> String {
        let rate = value as f64 / days as f64;
        format!("{rate:.1}")
    }

    let recent_contributions_days = recent_contributions_days.num_days() as u64;

    let mut message = format!(
        r#"# User {username} activity

- Account created at: {date} ({ago})
- Public repository count: {repos}
- Repositories created in past {recent_days} days: `{recent_repo_count}` ({recent_forks} of those are forks)

## GitHub activity in the past {recent_days} days
The user opened `{recent_pr_count}{more_prs}` PRs ({recent_pr_rate} per day) in `{pr_repo_count}` repo(s) and `{org_pr_count}` organization(s){opened_orgs}.

- {open_prs} are still open
- {merged_prs} were merged
- {closed_prs} were closed

## GitHub activity in the past {recent_contributions_days} days
- Created `{contribution_prs}` PRs ({contribution_pr_rate} per day)
- Created `{contribution_issues}` issues ({contribution_issue_rate} per day)
- Created `{contribution_commits}` commits ({contribution_commit_rate} per day)
- Created `{contribution_repos}` repositories ({contribution_repo_rate} per day)

## `{organization}` activity in the past {recent_days} days
The user opened `{org_recent_pr_count}{org_more_prs}` PRs ({recent_org_pr_rate} per day).

- {org_open_prs} are still open
- {org_merged_prs} were merged
- {org_closed_prs} were closed
"#,
        username = format!("[{username}](https://github.com/{username})"),
        date = format_date(Some(user.created_at)),
        ago = format!("`{}` days ago", (Utc::now() - user.created_at).num_days()),
        repos = user.public_repos,
        recent_pr_count = all_prs_stats.recent_pr_count,
        recent_pr_rate = rate(all_prs_stats.recent_pr_count, recent_days),
        org_recent_pr_count = org_prs_stats.recent_pr_count,
        recent_org_pr_rate = rate(org_prs_stats.recent_pr_count, recent_days),
        more_prs = if all_prs_stats.maybe_has_more {
            "+"
        } else {
            ""
        },
        org_more_prs = if org_prs_stats.maybe_has_more {
            "+"
        } else {
            ""
        },
        recent_repo_count = recently_opened_repos.len(),
        contribution_prs = contributions.total_created_prs,
        contribution_pr_rate = rate(contributions.total_created_prs, recent_contributions_days),
        contribution_commits = contributions.total_created_commits,
        contribution_commit_rate = rate(
            contributions.total_created_commits,
            recent_contributions_days
        ),
        contribution_issues = contributions.total_created_issues,
        contribution_issue_rate = rate(
            contributions.total_created_issues,
            recent_contributions_days
        ),
        contribution_repos = contributions.total_created_repos,
        contribution_repo_rate = rate(contributions.total_created_repos, recent_contributions_days),
    );

    let comments = ctx
        .github
        .recent_user_comments_in_org(username, organization, RECENT_COMMENTS_LIMIT)
        .await
        .context("Cannot load recent comments")?;

    if !comments.is_empty() {
        message.push_str(&format!("\n\n## Recent comments in `{organization}`\n"));
        for comment in &comments {
            message.push_str(&format_user_comment(comment));
        }
    }

    if !org_user_prs.is_empty() {
        message.push_str(&format!("\n\n## Recent PRs in `{organization}`\n"));
        for pr in org_user_prs.into_iter().take(10) {
            message.push_str(&format_user_pr(&pr));
        }
    }

    Ok(message)
}

struct PullRequestStats<'a> {
    recent_prs: Vec<&'a UserPullRequest>,
    recent_pr_count: u64,
    // Does the user possibly have more recent PRs than `recent_count`?
    // This can happen when we do not fetch enough PRs from GitHub.
    maybe_has_more: bool,
}

fn analyze_pr_stats(
    prs: &[UserPullRequest],
    pr_limit: usize,
    recent_days: u64,
) -> PullRequestStats<'_> {
    let recent_pr_cutoff = Utc::now() - Duration::days(recent_days as i64);
    let recent_prs: Vec<&UserPullRequest> = prs
        .iter()
        .filter(|pr| {
            let Some(date) = pr.created_at else {
                return false;
            };
            date >= recent_pr_cutoff
        })
        .collect();
    let oldest_pr_created_at = prs.last().and_then(|pr| pr.created_at);
    let maybe_has_more = oldest_pr_created_at
        .map(|date| date > recent_pr_cutoff)
        .unwrap_or(false)
        && prs.len() == pr_limit;

    PullRequestStats {
        recent_pr_count: recent_prs.len() as u64,
        recent_prs,
        maybe_has_more,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StatsMember {
    github: String,
    name: String,
    github_id: Option<u64>,
    expanded_from_team: Option<String>,
}

impl StatsMember {
    fn from_team_member(member: &TeamMember, team_name: &str) -> Self {
        Self {
            github: member.github.clone(),
            name: member.name.clone(),
            github_id: Some(member.github_id),
            expanded_from_team: Some(team_name.to_string()),
        }
    }
}

/// Normalizes a user-supplied `team-stats` query name against Rust teams and repository
/// adhoc groups using the same prefix rules as PR assignment (`@`, `<org>/`, `t-`/`T-`).
/// Returns `(canonical_team_name, canonical_adhoc_group_name)`.
fn resolve_stats_target_names<'a>(
    query: &'a str,
    repo_org: &str,
    teams: &'a Teams,
    adhoc_groups: Option<&HashMap<String, Vec<String>>>,
) -> (Option<&'a str>, Option<&'a str>) {
    let team_name =
        crate::handlers::assign::get_team_from_request(teams, query).map(|team| team.name.as_str());
    let group_candidate = crate::handlers::assign::strip_organization_prefix(repo_org, query);
    let adhoc_name = adhoc_groups.and_then(|groups| {
        [Some(group_candidate), team_name]
            .into_iter()
            .flatten()
            .find(|name| groups.contains_key(*name))
    });
    (team_name, adhoc_name)
}

/// Recursively expands an adhoc group definition into a sorted, deduplicated list of members.
/// Entries in an adhoc group may be nested adhoc groups, Rust team names, or `@username` handles.
fn expand_adhoc_group(
    group_name: &str,
    adhoc_groups: &HashMap<String, Vec<String>>,
    teams: &Teams,
    people: &People,
    repo_org: &str,
) -> Option<Vec<StatsMember>> {
    let initial_members = adhoc_groups.get(group_name)?;

    let people_by_lower: HashMap<String, (&str, &Person)> = people
        .people
        .iter()
        .map(|(login, person)| (login.to_lowercase(), (login.as_str(), person)))
        .collect();

    let mut seen_groups: HashSet<&str> = HashSet::from([group_name]);
    let mut members_by_lower: HashMap<String, StatsMember> = HashMap::new();
    let mut to_expand: Vec<&str> = initial_members.iter().map(String::as_str).collect();

    while let Some(entry) = to_expand.pop() {
        let maybe_group = crate::handlers::assign::strip_organization_prefix(repo_org, entry);
        let maybe_team = crate::handlers::assign::get_team_from_request(teams, entry);
        let maybe_user = entry.strip_prefix('@').unwrap_or(entry);

        if let Some(sub_group) = adhoc_groups.get(maybe_group) {
            if seen_groups.insert(maybe_group) {
                to_expand.extend(sub_group.iter().map(String::as_str));
            }
            continue;
        }

        if let Some(team) = maybe_team {
            for member in &team.members {
                let lower = member.github.to_lowercase();
                members_by_lower.insert(lower, StatsMember::from_team_member(member, &team.name));
            }
            continue;
        }

        if maybe_user.contains('/') {
            continue;
        }

        let lower = maybe_user.to_lowercase();
        members_by_lower.entry(lower.clone()).or_insert_with(|| {
            if let Some((canonical_login, person)) = people_by_lower.get(&lower) {
                StatsMember {
                    github: (*canonical_login).to_string(),
                    name: person.name.clone(),
                    github_id: Some(person.github_id),
                    expanded_from_team: None,
                }
            } else {
                StatsMember {
                    github: maybe_user.to_string(),
                    name: String::new(),
                    github_id: None,
                    expanded_from_team: None,
                }
            }
        });
    }

    let mut members: Vec<StatsMember> = members_by_lower.into_values().collect();
    members.sort_by(|a, b| a.github.cmp(&b.github));
    Some(members)
}

async fn team_status_cmd(ctx: &Context, query: &str, repo: &str) -> anyhow::Result<Option<String>> {
    let teams = ctx.team.teams().await?;

    let repo_info = ctx
        .github
        .repository(repo)
        .await
        .context("failed retrieving the repository informations")?;
    let config = match crate::config::get(&ctx.github, &repo_info).await {
        Ok(config) => Some(config),
        Err(crate::config::ConfigurationError::Missing) => None,
        Err(err) => return Err(err).context("failed to get triagebot configuration"),
    };
    let repo_org = repo_info.owner();
    let adhoc_groups = config
        .as_deref()
        .and_then(|c| c.assign.as_ref())
        .map(|a| &a.adhoc_groups);

    let (canonical_team_name, canonical_adhoc_name) =
        resolve_stats_target_names(query, repo_org, &teams, adhoc_groups);

    if canonical_team_name.is_none() && canonical_adhoc_name.is_none() {
        return Ok(Some(format!("Team or adhoc group `{query}` not found")));
    }

    let team_members: Option<Vec<StatsMember>> = canonical_team_name.and_then(|team_name| {
        teams.teams.get(team_name).map(|team| {
            let mut members: Vec<StatsMember> = team
                .members
                .iter()
                .map(|member| StatsMember::from_team_member(member, team_name))
                .collect();
            members.sort_by(|a, b| a.github.cmp(&b.github));
            members
        })
    });

    let adhoc_members: Option<Vec<StatsMember>> =
        if let (Some(group_name), Some(groups)) = (canonical_adhoc_name, adhoc_groups) {
            let people = ctx.team.people().await?;
            expand_adhoc_group(group_name, groups, &teams, &people, repo_org)
        } else {
            None
        };

    // Collect deduplicated usernames from both the team and adhoc group (if present)
    // so we only query the database once.
    let mut seen_usernames = HashSet::new();
    let usernames: Vec<&str> = team_members
        .iter()
        .flatten()
        .chain(adhoc_members.iter().flatten())
        .filter(|member| seen_usernames.insert(member.github.to_lowercase()))
        .map(|member| member.github.as_str())
        .collect();

    let db = ctx.db.get().await;
    let review_prefs: HashMap<String, ReviewPreferences> = get_review_prefs_batch(&db, &usernames)
        .await
        .context("cannot load review preferences")?
        .into_iter()
        .map(|(username, prefs)| (username.to_lowercase(), prefs))
        .collect();

    let adhoc_usernames: Option<HashSet<String>> = adhoc_members.as_ref().map(|members| {
        members
            .iter()
            .map(|member| member.github.to_lowercase())
            .collect()
    });

    let workqueue_arc = ctx
        .workqueue_map
        .get(repo)
        .unwrap_or_else(|| Arc::new(tokio::sync::RwLock::new(ReviewerWorkqueue::default())));
    let workqueue = workqueue_arc.read().await;

    let mut sections = Vec::new();
    if let (Some(team_name), Some(members)) = (canonical_team_name, &team_members) {
        let header = format!("`{team_name}` team stats for the `{repo}` repository:");
        sections.push(format_stats_section(
            &header,
            members,
            &review_prefs,
            repo,
            adhoc_usernames.as_ref(),
            &workqueue,
        ));
    }
    if let (Some(group_name), Some(members)) = (canonical_adhoc_name, &adhoc_members) {
        let header = format!("`{group_name}` adhoc group stats for the `{repo}` repository:");
        sections.push(format_stats_section(
            &header,
            members,
            &review_prefs,
            repo,
            None,
            &workqueue,
        ));
    }

    Ok(Some(sections.join("---\n\n")))
}

fn resolve_assigned_pr_count(
    member: &StatsMember,
    review_prefs: &HashMap<String, ReviewPreferences>,
    workqueue: &ReviewerWorkqueue,
) -> Option<u64> {
    member
        .github_id
        .or_else(|| {
            review_prefs
                .get(&member.github.to_lowercase())
                .map(|prefs| prefs.user_id)
        })
        .map(|id| workqueue.assigned_pr_count(id))
}

fn format_stats_section(
    header: &str,
    members: &[StatsMember],
    review_prefs: &HashMap<String, ReviewPreferences>,
    repo: &str,
    adhoc_group: Option<&HashSet<String>>,
    workqueue: &ReviewerWorkqueue,
) -> String {
    let assigned_count =
        |member: &StatsMember| resolve_assigned_pr_count(member, review_prefs, workqueue);

    let total_assigned: u64 = members.iter().filter_map(assigned_count).sum();

    let mut available = vec![];
    let mut full_capacity = vec![];
    let mut off_rotation = vec![];
    for member in members {
        let status = get_reviewer_status(member, review_prefs, repo, adhoc_group, workqueue);

        match status {
            ReviewerStatus::Available => available.push((member, status)),
            ReviewerStatus::FullCapacity => full_capacity.push((member, status)),
            status => off_rotation.push((member, status)),
        }
    }
    available.sort_by_key(|(member, _)| Reverse(assigned_count(member)));
    full_capacity.sort_by_key(|(member, _)| Reverse(assigned_count(member)));
    off_rotation.sort_by_key(|(member, status)| {
        (status.off_rotation_rank(), Reverse(assigned_count(member)))
    });

    let format_row = |(member, status): (&StatsMember, ReviewerStatus<'_>)| {
        let review_prefs = review_prefs.get(&member.github.to_lowercase());
        let max_capacity = review_prefs
            .as_ref()
            .and_then(|prefs| prefs.repo_review_prefs.get(repo))
            .and_then(|prefs| prefs.max_assigned_prs)
            .map(|c| c.to_string());
        let max_capacity = max_capacity.as_deref().unwrap_or("unlimited");
        let assigned_prs = assigned_count(member)
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".to_string());
        let display_name = if member.name.is_empty() {
            "—"
        } else {
            member.name.as_str()
        };

        format!(
            "| `{}` | {display_name} | `{assigned_prs}` | `{max_capacity}` | {status} |",
            member.github
        )
    };
    let write_table = |msg: &mut String,
                       members: Vec<(&StatsMember, ReviewerStatus<'_>)>,
                       title: &str,
                       align_left: bool| {
        if members.is_empty() {
            return;
        }
        let rows = members.into_iter().map(format_row).collect::<Vec<_>>();
        writeln!(
            msg,
            r"### {title} ({})
| Username | Name | Assigned PRs | Review capacity | Status |
|----------|------|-------------:|----------------:|:--------{}|",
            rows.len(),
            if align_left { "" } else { ":" }
        )
        .unwrap();
        writeln!(msg, "{}\n", rows.join("\n")).unwrap();
    };

    // e.g. 2 members, 5 PRs assigned
    let mut msg = format!(
        r#"{header}
{} {}, {} {} assigned

"#,
        members.len(),
        pluralize("member", members.len()),
        total_assigned,
        pluralize("PR", total_assigned as usize)
    );
    write_table(&mut msg, available, "Available", false);
    write_table(&mut msg, full_capacity, "Full capacity", false);
    write_table(&mut msg, off_rotation, "Off rotation", true);

    msg
}

enum ReviewerStatus<'a> {
    Available,
    FullCapacity,
    NotInAdhocGroup,
    OffRotationGlobally,
    OffRotationThroughTeam(&'a str),
}

impl ReviewerStatus<'_> {
    fn off_rotation_rank(&self) -> u8 {
        match self {
            ReviewerStatus::OffRotationGlobally => 0,
            ReviewerStatus::OffRotationThroughTeam(_) => 1,
            ReviewerStatus::NotInAdhocGroup => 2,
            ReviewerStatus::Available | ReviewerStatus::FullCapacity => 3,
        }
    }
}

impl std::fmt::Display for ReviewerStatus<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewerStatus::Available => f.write_str(":check:"),
            ReviewerStatus::FullCapacity => f.write_str(":stop_sign:"),
            ReviewerStatus::NotInAdhocGroup => f.write_str("Not in adhoc group"),
            ReviewerStatus::OffRotationGlobally => f.write_str("Off (global)"),
            ReviewerStatus::OffRotationThroughTeam(team) => write!(f, "Off ({team})"),
        }
    }
}

fn get_reviewer_status<'a>(
    member: &'a StatsMember,
    review_prefs: &HashMap<String, ReviewPreferences>,
    repo: &str,
    adhoc_group: Option<&HashSet<String>>,
    workqueue: &ReviewerWorkqueue,
) -> ReviewerStatus<'a> {
    let lower = member.github.to_lowercase();
    let prefs = review_prefs.get(&lower);
    let rotation_mode = prefs.map(|prefs| prefs.rotation_mode).unwrap_or_default();
    let off_rotation_team = member.expanded_from_team.as_deref().filter(|team| {
        prefs
            .and_then(|prefs| prefs.team_review_prefs.get(*team))
            .is_some_and(|prefs| !matches!(prefs.rotation_mode, RotationMode::OnRotation))
    });
    let in_adhoc_group = adhoc_group
        .map(|reviewers| reviewers.contains(&lower))
        .unwrap_or(true);
    let assigned_prs = resolve_assigned_pr_count(member, review_prefs, workqueue);
    let capacity_is_full = prefs
        .and_then(|prefs| prefs.repo_review_prefs.get(repo))
        .and_then(|prefs| prefs.max_assigned_prs)
        .zip(assigned_prs)
        .is_some_and(|(capacity, assigned)| capacity <= assigned as u32);
    if !in_adhoc_group {
        ReviewerStatus::NotInAdhocGroup
    } else if let Some(team) = off_rotation_team {
        ReviewerStatus::OffRotationThroughTeam(team)
    } else if !matches!(rotation_mode, RotationMode::OnRotation) {
        ReviewerStatus::OffRotationGlobally
    } else if capacity_is_full {
        ReviewerStatus::FullCapacity
    } else {
        ReviewerStatus::Available
    }
}

/// How does impersonation work for a given command.
enum ImpersonationMode {
    /// Impersonation is enabled, but the impersonated user will not be notified.
    /// Should only be used for commands that are "read-only".
    Silent,
    /// Impersonation is enabled and the impersonated user will be notified.
    Notify,
    /// Impersonation is disabled.
    /// Should be used for commands where impersonation doesn't make sense or if there are some
    /// specific permissions required to run the command.
    Disabled,
}

/// Returns the impersonation mode of the command.
fn get_cmd_impersonation_mode(cmd: &ChatCommand) -> ImpersonationMode {
    match cmd {
        ChatCommand::DocsUpdate
        | ChatCommand::GoalsPingOwners
        | ChatCommand::UserInfo { .. }
        | ChatCommand::TeamStats { .. }
        | ChatCommand::Unlock { .. }
        | ChatCommand::Lookup(_) => ImpersonationMode::Disabled,
        ChatCommand::Whoami => ImpersonationMode::Silent,
        ChatCommand::Work(cmd) => match cmd {
            WorkqueueCmd::Show { .. } => ImpersonationMode::Silent,
            WorkqueueCmd::SetPrLimit { .. }
            | WorkqueueCmd::SetRotationMode { .. }
            | WorkqueueCmd::SetTeamRotationMode { .. } => ImpersonationMode::Notify,
        },
    }
}

/// Commands for working with the workqueue, e.g. showing how many PRs are assigned
/// or modifying the PR review assignment limit.
async fn workqueue_commands(
    ctx: &Context,
    gh_id: u64,
    cmd: &WorkqueueCmd,
) -> anyhow::Result<Option<String>> {
    let db_client = ctx.db.get().await;

    let gh_username =
        ctx.team.username_from_gh_id(gh_id).await?.ok_or_else(|| {
            anyhow::anyhow!("Cannot find your GitHub username in the team database")
        })?;
    let user = DbUser {
        login: gh_username.clone(),
        id: gh_id,
    };
    let review_prefs = get_review_prefs(&db_client, gh_id)
        .await
        .context("Unable to retrieve your review preferences.")?;

    fn format_rotation_mode(mode: RotationMode) -> &'static str {
        match mode {
            RotationMode::OnRotation => "on rotation",
            RotationMode::OffRotation => "off rotation",
        }
    }

    let response = match cmd {
        WorkqueueCmd::Show { repo } => {
            let repo = normalize_repo(ctx, repo).await?;
            // Currently hardcoded to rust-lang/rust workqueue
            let mut assigned_prs = get_assigned_prs(ctx, &repo, gh_id)
                .await
                .into_iter()
                .collect::<Vec<_>>();
            assigned_prs.sort_by_key(|(pr_number, _)| *pr_number);

            let capacity = match review_prefs
                .repo_review_prefs
                .get(&repo)
                .map(|p| p.max_assigned_prs)
                .unwrap_or_default()
            {
                Some(max) => max.to_string(),
                None => String::from("Not set (i.e. unlimited)"),
            };
            let rotation_mode = format_rotation_mode(review_prefs.rotation_mode);

            let mut response = if assigned_prs.is_empty() {
                format!("There are no PRs in your `{repo}` review queue\n")
            } else {
                let prs = assigned_prs
                    .iter()
                    .map(|(pr_number, pr)| {
                        format!(
                            "- [#{pr_number}](https://github.com/{repo}/pull/{pr_number}) {}",
                            pr.title
                        )
                    })
                    .format("\n");
                format!(
                    "`{repo}` PRs in your review queue ({} {}):\n{prs}\n\n",
                    assigned_prs.len(),
                    pluralize("PR", assigned_prs.len())
                )
            };

            writeln!(response, "Review capacity: `{capacity}`\n")?;
            writeln!(response, "Rotation mode: *{rotation_mode}*\n")?;
            for (team, team_prefs) in &review_prefs.team_review_prefs {
                writeln!(
                    response,
                    "Team `{team}` rotation mode: *{}*\n",
                    format_rotation_mode(team_prefs.rotation_mode)
                )?;
            }

            writeln!(
                response,
                "*Note that only certain PRs that are assigned to you are included in your review queue.*"
            )?;
            response
        }
        WorkqueueCmd::SetPrLimit { limit, repo } => {
            let repo = normalize_repo(&ctx, repo).await?;
            let max_assigned_prs = match limit {
                WorkqueueLimit::Unlimited => None,
                WorkqueueLimit::Limit(limit) => Some(*limit),
            };
            upsert_repo_review_prefs(&db_client, user.into(), &repo, max_assigned_prs)
                .await
                .context("Error occurred while setting review preferences.")?;
            tracing::info!(
                "Setting max assigned PRs of `{gh_username}` in `{repo}` to {max_assigned_prs:?}"
            );
            format!(
                "Review capacity in `{repo}` set to {}",
                match max_assigned_prs {
                    Some(v) => v.to_string(),
                    None => "unlimited".to_string(),
                }
            )
        }
        WorkqueueCmd::SetRotationMode { rotation_mode } => {
            let rotation_mode = rotation_mode.0;
            upsert_user_review_prefs(&db_client, user.into(), rotation_mode)
                .await
                .context("Error occurred while setting review preferences.")?;
            tracing::info!("Setting rotation mode `{gh_username}` to {rotation_mode:?}");
            format!(
                "Rotation mode set to *{}*.",
                format_rotation_mode(rotation_mode)
            )
        }
        WorkqueueCmd::SetTeamRotationMode {
            team,
            rotation_mode,
        } => {
            let teams = ctx.team.teams().await?;
            if teams.teams.get(team).is_none() {
                return Err(anyhow::anyhow!(
                    "Team `{team}` not found in the team database."
                ));
            }
            let rotation_mode = rotation_mode.0;
            upsert_team_review_prefs(&db_client, user.into(), team, rotation_mode)
                .await
                .context("Error occurred while setting team review preferences.")?;
            tracing::info!(
                "Setting team rotation mode of `{gh_username}` for team `{team}` to {rotation_mode:?}"
            );
            let mut response = format!(
                "Rotation mode for team `{team}` set to *{}*.",
                format_rotation_mode(rotation_mode)
            );
            if rotation_mode == RotationMode::OnRotation
                && review_prefs.rotation_mode == RotationMode::OffRotation
            {
                writeln!(
                    response,
                    "\n\n**Warning**: your global rotation mode is still off, so no PRs will currently be assigned to you automatically.\nSend `work set-rotation-mode on` to resume the review rotation."
                )?;
            }

            response
        }
    };

    Ok(Some(response))
}

/// Checks if the given repository exists in the team database.
/// Also adds `rust-lang` prefix to the repo name if it does not contain a slash.
async fn normalize_repo(ctx: &Context, repo_name: &str) -> anyhow::Result<String> {
    let repos = ctx.team.repos().await?;
    let repo = if let Some((org, name)) = repo_name.split_once('/') {
        let Some(repos) = repos.repos.get(org) else {
            return Err(anyhow::anyhow!("Repository {repo_name} not found"));
        };
        let Some(repo) = repos.iter().find(|repo| repo.name == name) else {
            return Err(anyhow::anyhow!("Repository {repo_name} not found"));
        };
        repo
    } else {
        let mut matched_repos = repos
            .repos
            .values()
            .flatten()
            .filter(|repo| repo.name == repo_name);
        // No org found, try to look up by repo name
        if let Some(repo) = matched_repos.next() {
            if matched_repos.next().is_some() {
                return Err(anyhow::anyhow!(
                    "Name {repo_name} matched multiple repositories, please provide fully qualified name"
                ));
            } else {
                repo
            }
        } else {
            return Err(anyhow::anyhow!("Repository {repo_name} not found"));
        }
    };
    Ok(format!("{}/{}", repo.org, repo.name))
}

/// The `whoami` command displays the user's membership in Rust teams.
async fn whoami_cmd(ctx: &Context, gh_id: u64) -> anyhow::Result<Option<String>> {
    let gh_username =
        ctx.team.username_from_gh_id(gh_id).await?.ok_or_else(|| {
            anyhow::anyhow!("Cannot find your GitHub username in the team database")
        })?;
    let teams = ctx
        .team
        .teams()
        .await
        .context("cannot load team information")?;
    let mut entries = teams
        .teams
        .iter()
        .flat_map(|(_, team)| {
            team.members
                .iter()
                .filter(|member| member.github_id == gh_id)
                .map(move |member| (team, member))
        })
        .map(|(team, member)| {
            let main_role = if member.is_lead { "lead" } else { "member" };
            let mut entry = format!(
                "**{}** ({}): {main_role}",
                team.name,
                match team.kind {
                    TeamKind::Team => "team",
                    TeamKind::WorkingGroup => "working group",
                    TeamKind::ProjectGroup => "project group",
                    TeamKind::MarkerTeam => "marker team",
                    TeamKind::Unknown => "unknown team kind",
                }
            );
            if !member.roles.is_empty() {
                write!(entry, " (roles: {})", member.roles.join(", ")).unwrap();
            }
            entry
        })
        .collect::<Vec<String>>();
    entries.sort();

    let mut output = format!("You are **{gh_username}**.");
    if entries.is_empty() {
        output.push_str(" You are not a member of any Rust team.");
    } else {
        writeln!(output, " You are a member of the following Rust teams:")?;
        for entry in entries {
            writeln!(output, "- {entry}")?;
        }
    }
    Ok(Some(output))
}

async fn lookup_cmd(ctx: &Context, cmd: &LookupCmd) -> anyhow::Result<Option<String>> {
    let username = match &cmd {
        LookupCmd::Zulip { github_username } => github_username.clone(),
        // Usernames could contain spaces, so rejoin everything to serve as the username.
        LookupCmd::GitHub { zulip_username } => zulip_username.join(" "),
    };

    // The username could be a mention, which looks like this: `@**<username>**`, so strip the
    // extra sigils.
    let username = username.trim_matches(['@', '*']);

    match cmd {
        LookupCmd::GitHub { .. } => Ok(Some(lookup_github_username(ctx, username).await?)),
        LookupCmd::Zulip { .. } => Ok(Some(lookup_zulip_username(ctx, username).await?)),
    }
}

/// Tries to find a GitHub username from a Zulip username.
async fn lookup_github_username(ctx: &Context, zulip_username: &str) -> anyhow::Result<String> {
    let username_lowercase = zulip_username.to_lowercase();

    let users = ctx
        .zulip
        .get_zulip_users()
        .await
        .context("Cannot get Zulip users")?;

    let matched_users = users
        .iter()
        .filter(|user| user.name.to_lowercase() == username_lowercase)
        .collect::<Vec<_>>();

    // Multiple Zulip users can have the same display name
    // So gather results for all of them
    let mut user_results = vec![];
    for matched_user in matched_users {
        // Note: anyone can configure arbitrary GitHub username on their Zulip profile.
        // So we do not trust what is on Zulip (which could be extracted out of custom profile values)
        // and instead take the team database as the ground truth.
        let zulip_id = matched_user.user_id;
        let Some(gh_id) = ctx.team.zulip_to_github_id(zulip_id).await? else {
            user_results.push(format!("{} was not found in team Zulip mapping. Maybe they do not have zulip-id configured in team.", format_zulip_mention(Mention::User(matched_user.user_id), PingMode::Silent)));
            continue;
        };
        let Some(github_username) = ctx.team.username_from_gh_id(gh_id).await? else {
            user_results.push(format!(
                "{} was not found in the team database.",
                format_zulip_mention(Mention::User(matched_user.user_id), PingMode::Silent)
            ));
            continue;
        };
        user_results.push(format!(
            "{}'s GitHub profile is [{github_username}](https://github.com/{github_username}).",
            format_zulip_mention(Mention::User(matched_user.user_id), PingMode::Silent)
        ));
    }

    match user_results.as_slice() {
        [] => Ok(format!(
            "Zulip user {zulip_username} was not found on Zulip",
        )),
        [msg] => Ok(msg.clone()),
        messages => {
            let mut result = format!(
                "Found {} users matching username {zulip_username}\n\n",
                messages.len()
            );
            for msg in messages {
                writeln!(result, "- {msg}",).unwrap();
            }
            Ok(result)
        }
    }
}

/// Tries to find a Zulip username from a GitHub username.
async fn lookup_zulip_username(ctx: &Context, gh_username: &str) -> anyhow::Result<String> {
    // We do not trust GitHub profile fields entered on Zulip, they can be modified arbitrarily
    // We only trust the team database
    let zulip_id = async move {
        let people = ctx.team.people().await?.people;

        // Lookup the person in the team DB
        let Some(person) = people.get(gh_username).or_else(|| {
            let username_lowercase = gh_username.to_lowercase();
            people
                .keys()
                .find(|key| key.to_lowercase() == username_lowercase)
                .and_then(|key| people.get(key))
        }) else {
            return Ok(None);
        };

        let Some(zulip_id) = ctx.team.github_to_zulip_id(person.github_id).await? else {
            return Ok(None);
        };
        anyhow::Ok(Some(zulip_id))
    }
    .await?;
    let Some(zulip_id) = zulip_id else {
        return Ok(format!(
            "No Zulip account found for GitHub username `{gh_username}`."
        ));
    };

    Ok(format!(
        "The GitHub user `{gh_username}` has Zulip account: {}",
        format_zulip_mention(Mention::User(zulip_id), PingMode::Silent)
    ))
}

/// Yank a crate on crates.io, if the user has permissions for it.
async fn yank_crate_cmd(
    ctx: &Context,
    gh_id: u64,
    krate: &str,
    version: &semver::Version,
    message_data: &Message,
) -> anyhow::Result<Option<String>> {
    if let Err(error) = check_yank_stream(message_data) {
        return Ok(Some(error));
    }
    if let Err(error) = check_crate_info(krate) {
        return Ok(Some(error));
    }

    if !owns_crate(ctx, gh_id, krate).await? {
        return Ok(Some(
            "You do not have permissions to yank this crate".to_string(),
        ));
    }

    ctx.crates_io
        .yank_crate(krate, version)
        .await
        .context("Cannot yank crate")?;

    Ok(Some(format!(
        "Crate `{krate}@{version}` was successfully yanked by {}",
        format_zulip_mention(Mention::User(message_data.sender_id), PingMode::Silent)
    )))
}

/// Unyank a crate on crates.io, if the user has permissions for it.
async fn unyank_crate_cmd(
    ctx: &Context,
    gh_id: u64,
    krate: &str,
    version: &semver::Version,
    message_data: &Message,
) -> anyhow::Result<Option<String>> {
    if let Err(error) = check_yank_stream(message_data) {
        return Ok(Some(error));
    }
    if let Err(error) = check_crate_info(krate) {
        return Ok(Some(error));
    }

    if !owns_crate(ctx, gh_id, krate).await? {
        return Ok(Some(
            "You do not have permissions to unyank this crate".to_string(),
        ));
    }

    ctx.crates_io
        .unyank_crate(krate, version)
        .await
        .context("Cannot unyank crate")?;

    Ok(Some(format!(
        "Crate `{krate}@{version}` was successfully unyanked by {}",
        format_zulip_mention(Mention::User(message_data.sender_id), PingMode::Silent)
    )))
}

/// Checks whether the krate name look correct, i.e. do not contain any suspicious
/// characters.
fn check_crate_info(krate: &str) -> Result<(), String> {
    if !krate
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("Crate name contains invalid characters".to_string());
    }

    Ok(())
}

/// Stream that has to be used for yanking/unyanking of crates.
/// Corresponds to the #t-infra channel.
///
/// Note: if you change this ID, do not forget to update the channel name in
/// `check_yank_stream`.
const YANK_CHANNEL_ID: u64 = 242791;

/// Topic in `YANK_STREAM_ID` that has to be used for yanking/unyanking of crates.
const YANK_TOPIC: &str = "Crate yanking/unyanking";

/// Checks if the message was sent to a stream that is allowed to yank/unyank crates.
/// If not, returns an error message.
fn check_yank_stream(message: &Message) -> Result<(), String> {
    let Some(stream_id) = message.stream_id else {
        return Err("Message was not sent to a channel".to_string());
    };
    let Some(topic) = &message.subject else {
        return Err("Message was not sent to a topic".to_string());
    };

    if stream_id != YANK_CHANNEL_ID || topic != YANK_TOPIC {
        Err(format!(
            "Yanking and unyanking can only be performed in the #t-infra > {YANK_TOPIC} topic"
        ))
    } else {
        Ok(())
    }
}

/// Returns Ok(true) if user with the given GitHub id is a member of a team that owns `krate`
/// in the team database (and thus on crates.io).
async fn owns_crate(ctx: &Context, gh_id: u64, krate: &str) -> anyhow::Result<bool> {
    let crate_map = ctx
        .team
        .crate_map()
        .await
        .context("Cannot load crate map")?;
    let Some(krate) = crate_map.crates.get(krate) else {
        return Err(anyhow::anyhow!(
            "Couldn't find {krate} in the team database"
        ));
    };
    let teams = ctx.team.teams().await?;
    for team in &krate.teams {
        let Some(team) = teams.teams.get(team.as_str()) else {
            continue;
        };
        if team
            .members
            .iter()
            .find(|member| member.github_id == gh_id)
            .is_some()
        {
            return Ok(true);
        }
    }

    Ok(false)
}

pub(crate) struct MessageApiRequest<'a> {
    /// The recipient of the message. Could be DM or a Stream
    pub(crate) recipient: Recipient<'a>,
    /// The content of the message
    pub(crate) content: &'a str,
}

impl<'a> MessageApiRequest<'_> {
    pub fn new(stream_id: u64, subject: &'a str, content: &'a str) -> MessageApiRequest<'a> {
        MessageApiRequest {
            recipient: Recipient::Stream {
                id: stream_id,
                topic: subject,
            },
            content,
        }
    }

    // note: the Zulip Message API cannot yet pin exactly a single message so the link in the GitHub comment will be to the whole topic
    // See: https://rust-lang.zulipchat.com/#narrow/channel/122653-zulip/topic/.22near.22.20parameter.20in.20payload.20of.20send.20message.20API
    pub fn url(&self, zulip: &ZulipClient) -> String {
        self.recipient.url(zulip)
    }

    pub(crate) async fn send(&self, client: &ZulipClient) -> anyhow::Result<MessageApiResponse> {
        client.send_message(self.recipient, self.content).await
    }
}

#[derive(Debug)]
pub struct UpdateMessageApiRequest<'a> {
    pub message_id: u64,
    pub topic: Option<&'a str>,
    pub propagate_mode: Option<&'a str>,
    pub content: Option<&'a str>,
}

impl UpdateMessageApiRequest<'_> {
    pub async fn send(&self, client: &ZulipClient) -> anyhow::Result<()> {
        client
            .update_message(
                self.message_id,
                self.topic,
                self.propagate_mode,
                self.content,
            )
            .await
    }
}

#[derive(serde::Serialize, Debug)]
struct ResponseNotRequired {
    response_not_required: bool,
}

#[derive(serde::Serialize, Debug, Copy, Clone)]
struct AddReaction<'a> {
    message_id: u64,
    emoji_name: &'a str,
}

impl AddReaction<'_> {
    pub async fn send(self, client: &ZulipClient) -> anyhow::Result<()> {
        client.add_reaction(self.message_id, self.emoji_name).await
    }
}

struct WaitingMessage<'a> {
    primary: &'a str,
    emoji: &'a [&'a str],
}

impl WaitingMessage<'static> {
    fn end_topic() -> Self {
        WaitingMessage {
            primary: "Does anyone have something to add on the current topic?\n\
                  React with :working_on_it: if you have something to say.\n\
                  React with :all_good: if not.",
            emoji: &["working_on_it", "all_good"],
        }
    }

    fn end_meeting() -> Self {
        WaitingMessage {
            primary: "Does anyone have something to bring up?\n\
                  React with :working_on_it: if you have something to say.\n\
                  React with :all_good: if you're ready to end the meeting.",
            emoji: &["working_on_it", "all_good"],
        }
    }
    fn start_reading() -> Self {
        WaitingMessage {
            primary: "Click on the :book: when you start reading (and leave it clicked).\n\
                      Click on the :checkered_flag: when you finish reading.",
            emoji: &["book", "checkered_flag"],
        }
    }
}

async fn post_waiter(
    ctx: &Context,
    message: &Message,
    waiting: WaitingMessage<'_>,
) -> anyhow::Result<Option<String>> {
    let posted = MessageApiRequest {
        recipient: Recipient::Stream {
            id: message
                .stream_id
                .ok_or_else(|| format_err!("private waiting not supported, missing stream id"))?,
            topic: message
                .subject
                .as_deref()
                .ok_or_else(|| format_err!("private waiting not supported, missing topic"))?,
        },
        content: waiting.primary,
    }
    .send(&ctx.zulip)
    .await?;

    for reaction in waiting.emoji {
        AddReaction {
            message_id: posted.message_id,
            emoji_name: reaction,
        }
        .send(&ctx.zulip)
        .await
        .context("emoji reaction failed")?;
    }

    Ok(None)
}

async fn goals_ping_owners(
    ctx: Arc<Context>,
    message: &Message,
    gh_id: u64,
) -> anyhow::Result<String> {
    if !goals::is_goals_member(&ctx.team, gh_id).await? {
        return Ok("Only @*T-goals* members can run this command.".to_string());
    }

    let message = message.clone();
    tokio::task::spawn(async move {
        let response = match goals::ping_owners(&ctx.github, &ctx.zulip, &ctx.team, false).await {
            Ok(()) => "Goal owner pings finished.".to_string(),
            Err(e) => format!("Goal owner pings failed: {e:#}"),
        };
        let message = MessageApiRequest {
            recipient: message.sender_to_recipient(),
            content: &response,
        };
        if let Err(e) = message.send(&ctx.zulip).await {
            log::error!("failed to send Zulip response: {e:?}\nresponse was:\n{response}");
        }
    });
    Ok("Goal owner pings started.".to_string())
}

fn trigger_docs_update(ctx: Arc<Context>, message: &Message) -> anyhow::Result<Option<String>> {
    let message = message.clone();
    // The default Zulip timeout of 10 seconds can be too short, so process in
    // the background.
    tokio::task::spawn(async move {
        let response = match docs_update(&ctx).await {
            Ok(None) => "No updates found.".to_string(),
            Ok(Some(pr)) => format!("Created docs update PR <{}>", pr.html_url),
            Err(e) => {
                // Don't send errors to Zulip since they may contain sensitive data.
                log::error!("Docs update via Zulip failed: {e:?}");
                "Docs update failed, please check the logs for more details.".to_string()
            }
        };
        let recipient = message.sender_to_recipient();
        let message = MessageApiRequest {
            recipient,
            content: &response,
        };
        if let Err(e) = message.send(&ctx.zulip).await {
            log::error!("failed to send Zulip response: {e:?}\nresponse was:\n{response}");
        }
    });
    Ok(Some(
        "Docs update in progress, I'll let you know when I'm finished.".to_string(),
    ))
}

/// Formats user's GitHub comment for display in the Zulip message.
pub fn format_user_comment(comment: &UserComment) -> String {
    // Limit the size of the comment to avoid running into Zulip max message size limits
    let snippet = truncate_and_normalize(&comment.body, 300);
    let date = format_date(comment.created_at);

    format!(
        "- {title} ([{repo}#{number}]({comment_url}), {date}):\n  > {snippet}\n",
        title = truncate_and_normalize(&comment.issue_title, 60),
        comment_url = comment.comment_url,
        repo = comment.repo_name,
        number = comment.issue_number
    )
}

/// Formats user's GitHub PR for display in the Zulip message.
pub fn format_user_pr(pr: &UserPullRequest) -> String {
    let snippet = truncate_and_normalize(&pr.body, 300);
    let date = format_date(pr.created_at);
    let pre_snippet = if snippet.is_empty() {
        // Using empty > without text would break following lines
        ""
    } else {
        "\n  >"
    };

    format!(
        "- {title} ([{repo}#{number}]({pr_url}), {date}) {state}{pre_snippet}{snippet}\n",
        title = truncate_and_normalize(&pr.title, 60),
        repo = pr.repo_name,
        number = pr.number,
        pr_url = pr.url,
        state = match pr.state {
            PullRequestState::Open => ":green_circle:",
            PullRequestState::Closed => ":red_circle:",
            PullRequestState::Merged => ":purple_circle:",
        }
    )
}

/// Mention of a user or a group.
pub enum Mention<'a> {
    /// User id.
    User(u64),
    /// Group name.
    Group(&'a str),
}

/// Ping mode for @<user> mentions on Zulip.
pub enum PingMode {
    /// Do not ping the person
    Silent,
    /// Ping the person
    Ping,
}

pub fn format_zulip_mention(mention: Mention<'_>, ping: PingMode) -> String {
    // Rendering the username directly was running into some encoding issues, so we use
    // the special `|<user-id>` syntax instead.
    // @**|<zulip-id>** is Zulip syntax that will render as the username (and a link) of the user
    // with the given Zulip ID.
    let ping = match ping {
        PingMode::Silent => "_",
        PingMode::Ping => "",
    };
    match mention {
        Mention::User(id) => format!("@{ping}**|{id}**"),
        Mention::Group(name) => format!("@{ping}*|{name}*"),
    }
}

fn format_date(date: Option<DateTime<Utc>>) -> String {
    date.map(|dt| format!("<time:{}>", dt.to_rfc3339()))
        .unwrap_or_else(|| "unknown date".to_string())
}

/// Truncates the given text to the specified length, adding ellipsis if needed.
/// Also removes various special Markdown symbols from it.
fn truncate_and_normalize(text: &str, max_len: usize) -> String {
    let normalized = parser::strip_markdown(text);

    if normalized.len() <= max_len {
        normalized
    } else {
        let truncated: String = normalized.chars().take(max_len - 1).collect();
        format!("{truncated}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::review_prefs::{UserRepoReviewPreferences, UserTeamReviewPreferences};
    use crate::handlers::pr_tracking::AssignedPullRequest;
    use rust_team_data::v1::{GitHubTeam, Team, TeamGitHub};

    fn stats_member(
        github: &str,
        name: &str,
        github_id: Option<u64>,
        team: Option<&str>,
    ) -> StatsMember {
        StatsMember {
            github: github.to_string(),
            name: name.to_string(),
            github_id,
            expanded_from_team: team.map(str::to_string),
        }
    }

    fn make_person(name: &str, github_id: u64) -> Person {
        Person {
            name: name.to_string(),
            email: None,
            github_id,
            github_sponsors: false,
        }
    }

    fn make_team(name: &str, members: Vec<(&str, &str, u64)>) -> Team {
        Team {
            name: name.to_string(),
            kind: TeamKind::Team,
            subteam_of: None,
            top_level: None,
            members: members
                .into_iter()
                .map(|(github, name, github_id)| TeamMember {
                    name: name.to_string(),
                    github: github.to_string(),
                    github_id,
                    is_lead: false,
                    roles: vec![],
                    google_workspace: None,
                })
                .collect(),
            alumni: vec![],
            github: Some(TeamGitHub {
                teams: vec![GitHubTeam {
                    org: "rust-lang".to_string(),
                    name: format!("t-{name}"),
                    can_ping: false,
                    members: vec![],
                }],
            }),
            website_data: None,
            roles: vec![],
            google_workspace_saml_group: None,
        }
    }

    #[test]
    fn resolve_stats_target_names_handles_prefixes() {
        let teams = Teams {
            teams: [
                (
                    "compiler".to_string(),
                    make_team("compiler", vec![("oli-obk", "Oliver", 1)]),
                ),
                (
                    "libs".to_string(),
                    make_team("libs", vec![("alice", "Alice", 2)]),
                ),
            ]
            .into_iter()
            .collect(),
        };
        let adhoc_groups = HashMap::from([
            ("libs".to_string(), vec!["@alice".to_string()]),
            ("libs-extra".to_string(), vec!["@bob".to_string()]),
        ]);
        let groups = Some(&adhoc_groups);

        for (query, expected) in [
            ("compiler", (Some("compiler"), None)),
            ("T-compiler", (Some("compiler"), None)),
            ("@rust-lang/t-compiler", (Some("compiler"), None)),
            ("libs-extra", (None, Some("libs-extra"))),
            ("@rust-lang/libs-extra", (None, Some("libs-extra"))),
            ("libs", (Some("libs"), Some("libs"))),
            ("@rust-lang/libs", (None, Some("libs"))),
            ("T-libs", (Some("libs"), Some("libs"))),
            ("@rust-lang/t-libs", (Some("libs"), Some("libs"))),
            ("nonexistent", (None, None)),
        ] {
            assert_eq!(
                resolve_stats_target_names(query, "rust-lang", &teams, groups),
                expected,
                "query: {query}"
            );
        }
    }

    #[test]
    fn expand_adhoc_group_resolves_entries_and_cycles() {
        let adhoc_groups = HashMap::from([
            (
                "libs".to_string(),
                vec![
                    "@Mark-Simulacrum".to_string(),
                    "@libs-extra".to_string(),
                    "@rust-lang/t-libs-contributors".to_string(),
                    "T-compiler".to_string(),
                    "@external-user".to_string(),
                    "@mark-simulacrum".to_string(),
                    "other-org/unknown-team".to_string(),
                ],
            ),
            (
                "libs-extra".to_string(),
                vec!["@workingjubilee".to_string(), "libs".to_string()],
            ),
            (
                "user-then-team".to_string(),
                vec!["@jhpratt".to_string(), "libs-contributors".to_string()],
            ),
            (
                "team-then-user".to_string(),
                vec!["libs-contributors".to_string(), "@jhpratt".to_string()],
            ),
        ]);
        let teams = Teams {
            teams: [
                (
                    "libs-contributors".to_string(),
                    make_team("libs-contributors", vec![("jhpratt", "Jacob Pratt", 3)]),
                ),
                (
                    "compiler".to_string(),
                    make_team("compiler", vec![("oli-obk", "Oliver Schneider", 4)]),
                ),
            ]
            .into_iter()
            .collect(),
        };
        let people = People {
            people: [
                (
                    "Mark-Simulacrum".to_string(),
                    make_person("Mark Rousskov", 1),
                ),
                (
                    "workingjubilee".to_string(),
                    make_person("Jubilee Young", 2),
                ),
            ]
            .into_iter()
            .collect(),
        };

        assert_eq!(
            expand_adhoc_group("libs", &adhoc_groups, &teams, &people, "rust-lang").unwrap(),
            vec![
                stats_member("Mark-Simulacrum", "Mark Rousskov", Some(1), None),
                stats_member("external-user", "", None, None),
                stats_member("jhpratt", "Jacob Pratt", Some(3), Some("libs-contributors")),
                stats_member("oli-obk", "Oliver Schneider", Some(4), Some("compiler")),
                stats_member("workingjubilee", "Jubilee Young", Some(2), None),
            ]
        );
        let overlap = vec![stats_member(
            "jhpratt",
            "Jacob Pratt",
            Some(3),
            Some("libs-contributors"),
        )];
        assert_eq!(
            expand_adhoc_group(
                "user-then-team",
                &adhoc_groups,
                &teams,
                &people,
                "rust-lang"
            )
            .unwrap(),
            overlap
        );
        assert_eq!(
            expand_adhoc_group(
                "team-then-user",
                &adhoc_groups,
                &teams,
                &people,
                "rust-lang"
            )
            .unwrap(),
            overlap
        );
        assert!(
            expand_adhoc_group("nonexistent", &adhoc_groups, &teams, &people, "rust-lang")
                .is_none()
        );
    }

    #[test]
    fn format_stats_section_renders_statuses_and_external_users() {
        let make_prs = |count: u64| {
            (1..=count)
                .map(|n| {
                    (
                        n,
                        AssignedPullRequest {
                            title: format!("PR {n}"),
                        },
                    )
                })
                .collect()
        };
        let prefs = |user_id, rotation_mode, team: Option<&str>, max_assigned_prs: Option<u32>| {
            ReviewPreferences {
                user_id,
                rotation_mode,
                team_review_prefs: team
                    .map(|t| {
                        HashMap::from([(
                            t.to_string(),
                            UserTeamReviewPreferences {
                                rotation_mode: RotationMode::OffRotation,
                            },
                        )])
                    })
                    .unwrap_or_default(),
                repo_review_prefs: max_assigned_prs
                    .map(|limit| {
                        HashMap::from([(
                            "rust-lang/rust".to_string(),
                            UserRepoReviewPreferences {
                                max_assigned_prs: Some(limit),
                            },
                        )])
                    })
                    .unwrap_or_default(),
            }
        };

        let review_prefs = HashMap::from([
            (
                "external".to_string(),
                prefs(99, RotationMode::OnRotation, None, Some(1)),
            ),
            (
                "direct".to_string(),
                prefs(2, RotationMode::OnRotation, Some("libs"), None),
            ),
            (
                "from-team".to_string(),
                prefs(3, RotationMode::OnRotation, Some("libs-contributors"), None),
            ),
            (
                "frank".to_string(),
                prefs(10, RotationMode::OffRotation, None, None),
            ),
            (
                "heidi".to_string(),
                prefs(12, RotationMode::OnRotation, Some("libs"), None),
            ),
        ]);
        let workqueue = ReviewerWorkqueue::new(HashMap::from([
            (99, make_prs(1)),
            (10, make_prs(1)),
            (11, make_prs(2)),
            (12, make_prs(3)),
        ]));

        // Adhoc section: external user_id fallback, unknown external `?`/`—`, and team origin.
        let adhoc_members = vec![
            stats_member("external", "", None, None),
            stats_member("unknown", "", None, None),
            stats_member("direct", "Direct", Some(2), None),
            stats_member("from-team", "From Team", Some(3), Some("libs-contributors")),
        ];
        let adhoc_section = format_stats_section(
            "`libs` adhoc group stats for the `rust-lang/rust` repository:",
            &adhoc_members,
            &review_prefs,
            "rust-lang/rust",
            None,
            &workqueue,
        );
        assert!(adhoc_section.contains("4 members, 1 PR assigned"));
        assert!(adhoc_section.contains("| `external` | — | `1` | `1` | :stop_sign: |"));
        assert!(adhoc_section.contains("| `unknown` | — | `?` | `unlimited` | :check: |"));
        assert!(adhoc_section.contains("| `direct` | Direct | `0` | `unlimited` | :check: |"));
        assert!(
            adhoc_section.contains(
                "| `from-team` | From Team | `0` | `unlimited` | Off (libs-contributors) |"
            )
        );
        assert!(!adhoc_section.contains("Not in adhoc group"));

        // Team section: off-rotation total rank order (global < team < not in adhoc) despite PR counts 1, 3, 2.
        let team_members = vec![
            stats_member("frank", "Frank", Some(10), Some("libs")),
            stats_member("grace", "Grace", Some(11), Some("libs")),
            stats_member("heidi", "Heidi", Some(12), Some("libs")),
        ];
        let adhoc_usernames = HashSet::from(["frank".to_string(), "heidi".to_string()]);
        let team_section = format_stats_section(
            "`libs` team stats for the `rust-lang/rust` repository:",
            &team_members,
            &review_prefs,
            "rust-lang/rust",
            Some(&adhoc_usernames),
            &workqueue,
        );
        assert!(
            team_section.contains("| `grace` | Grace | `2` | `unlimited` | Not in adhoc group |")
        );
        let frank_pos = team_section.find("| `frank` |").unwrap();
        let heidi_pos = team_section.find("| `heidi` |").unwrap();
        let grace_pos = team_section.find("| `grace` |").unwrap();
        assert!(frank_pos < heidi_pos && heidi_pos < grace_pos);
    }
}
