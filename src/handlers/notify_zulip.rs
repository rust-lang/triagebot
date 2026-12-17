//! Handles sending messages to the Zulip chat instance.
//!
//! Configured in [notify-zulip.*] sections
//!

use crate::github::GitHubUser;
use crate::utils::pin_to_body;
use crate::zulip::api::Recipient;
use crate::zulip::{Mention, PingMode, format_zulip_mention};
use crate::{
    config::{NotifyZulipConfig, NotifyZulipLabelConfig, NotifyZulipTablesConfig},
    github::{Issue, IssuesAction, IssuesEvent, Label},
    handlers::Context,
};
use futures::future::join_all;
use octocrab::models::issues::IssueStateReason;
use tracing as log;

pub(super) struct NotifyZulipInput {
    notification_type: NotificationType,
    /// Label that triggered this notification.
    ///
    /// For example, if an `I-prioritize` issue is closed,
    /// this field will be `I-prioritize`.
    label: Label,
    /// List of strings for tables such as [notify-zulip."beta-nominated"]
    /// and/or [notify-zulip."beta-nominated".compiler]
    include_config_names: Vec<String>,
}

pub(super) enum NotificationType {
    Labeled,
    Unlabeled,
    Closed(CloseKind),
    Reopened,
}

/// A successful close is a merged pull request or an issue closed as completed.
/// Issues and pull requests otherwise share [`CloseKind::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseKind {
    Success,
    Other,
}

fn close_kind(issue: &Issue) -> CloseKind {
    let success = if issue.is_pr() {
        issue.merged_at.is_some()
    } else {
        matches!(issue.state_reason, Some(IssueStateReason::Completed))
    };
    if success {
        CloseKind::Success
    } else {
        CloseKind::Other
    }
}

/// `message_on_close_success` is used for a successful close when it is set.
/// Every other close, and a successful close with no success message, uses
/// `message_on_close`.
fn close_messages(config: &NotifyZulipLabelConfig, kind: CloseKind) -> &[String] {
    if kind == CloseKind::Success && !config.messages_on_close_success.is_empty() {
        &config.messages_on_close_success
    } else {
        &config.messages_on_close
    }
}

pub(super) async fn parse_input(
    _ctx: &Context,
    event: &IssuesEvent,
    config: Option<&NotifyZulipConfig>,
) -> Result<Option<Vec<NotifyZulipInput>>, String> {
    let Some(config) = config else {
        return Ok(None);
    };

    match &event.action {
        IssuesAction::Labeled { label } | IssuesAction::Unlabeled { label: Some(label) } => {
            let applied_label = label.clone();
            Ok(config
                .labels
                .get(&applied_label.name)
                .and_then(|label_config| {
                    parse_label_change_input(event, applied_label, label_config)
                })
                .map(|input| vec![input]))
        }
        // We skip the "issue opened" webhook: it would be redundant with "labeled"
        // and cause the event to be handled twice.
        //
        // https://rust-lang.zulipchat.com/#narrow/channel/224082-triagebot/topic/Duplicate.20messages.20for.20Zulip.20notifications.3F/with/630650250
        IssuesAction::Closed | IssuesAction::Reopened => {
            Ok(Some(parse_close_reopen_input(event, config)))
        }
        _ => Ok(None),
    }
}

fn parse_label_change_input(
    event: &IssuesEvent,
    label: Label,
    config: &NotifyZulipTablesConfig,
) -> Option<NotifyZulipInput> {
    let mut include_config_names: Vec<String> = vec![];

    for (name, label_config) in &config.subtables {
        if has_all_required_labels(&event.issue, label_config) {
            match event.action {
                IssuesAction::Labeled { .. } if !label_config.messages_on_add.is_empty() => {
                    include_config_names.push(name.to_string());
                }
                IssuesAction::Unlabeled { .. } if !label_config.messages_on_remove.is_empty() => {
                    include_config_names.push(name.to_string());
                }
                _ => (),
            }
        }
    }

    if include_config_names.is_empty() {
        // It seems that there is no match between this event and any notify-zulip config, ignore this event
        return None;
    }

    match event.action {
        IssuesAction::Labeled { .. } => Some(NotifyZulipInput {
            notification_type: NotificationType::Labeled,
            label,
            include_config_names,
        }),
        IssuesAction::Unlabeled { .. } => Some(NotifyZulipInput {
            notification_type: NotificationType::Unlabeled,
            label,
            include_config_names,
        }),
        _ => None,
    }
}

fn parse_close_reopen_input(
    event: &IssuesEvent,
    global_config: &NotifyZulipConfig,
) -> Vec<NotifyZulipInput> {
    let close_kind = close_kind(&event.issue);
    event
        .issue
        .labels
        .iter()
        .cloned()
        .filter_map(|label| {
            global_config
                .labels
                .get(&label.name)
                .map(|config| (label, config))
        })
        .filter_map(|(label, config)| {
            let mut include_config_names: Vec<String> = vec![];

            for (name, label_config) in &config.subtables {
                if has_all_required_labels(&event.issue, label_config) {
                    match event.action {
                        IssuesAction::Closed
                            if !close_messages(label_config, close_kind).is_empty() =>
                        {
                            include_config_names.push(name.to_string());
                        }
                        IssuesAction::Reopened if !label_config.messages_on_reopen.is_empty() => {
                            include_config_names.push(name.to_string());
                        }
                        _ => (),
                    }
                }
            }

            if include_config_names.is_empty() {
                // It seems that there is no match between this event and any notify-zulip config, ignore this event
                return None;
            }

            match event.action {
                IssuesAction::Closed => Some(NotifyZulipInput {
                    notification_type: NotificationType::Closed(close_kind),
                    label,
                    include_config_names,
                }),
                IssuesAction::Reopened => Some(NotifyZulipInput {
                    notification_type: NotificationType::Reopened,
                    label,
                    include_config_names,
                }),
                _ => None,
            }
        })
        .collect()
}

fn has_all_required_labels(issue: &Issue, config: &NotifyZulipLabelConfig) -> bool {
    for req_label in &config.required_labels {
        if !pattern_matches_labels(issue, req_label) {
            return false;
        }
    }
    for req_not_label in &config.excluded_labels {
        if pattern_matches_labels(issue, req_not_label) {
            return false;
        }
    }
    true
}

fn pattern_matches_labels(issue: &Issue, pattern: &str) -> bool {
    let pattern = match globset::Glob::new(pattern) {
        Ok(pattern) => pattern,
        Err(err) => {
            log::error!("Invalid glob pattern: {err}");
            return false;
        }
    };
    let matcher = pattern.compile_matcher();
    issue.labels().iter().any(|l| matcher.is_match(&l.name))
}

pub(super) async fn handle_input(
    ctx: &Context,
    config: &NotifyZulipConfig,
    event: &IssuesEvent,
    inputs: Vec<NotifyZulipInput>,
) -> anyhow::Result<()> {
    for input in inputs {
        let tables_config = &config.labels[&input.label.name];

        // Get valid label configs
        let mut label_configs: Vec<&NotifyZulipLabelConfig> = vec![];
        for name in input.include_config_names {
            label_configs.push(&tables_config.subtables[&name]);
        }

        for label_config in label_configs {
            let config = label_config;

            let topic = &config.topic;
            let topic = topic.replace("{number}", &event.issue.number.to_string());
            let mut topic = topic.replace("{title}", &event.issue.title);
            // Truncate to 60 chars (a Zulip limitation)
            let mut chars = topic.char_indices().skip(59);
            if let (Some((len, _)), Some(_)) = (chars.next(), chars.next()) {
                topic.truncate(len);
                topic.push('…');
            }

            let msgs = match input.notification_type {
                NotificationType::Labeled => &config.messages_on_add,
                NotificationType::Unlabeled => &config.messages_on_remove,
                NotificationType::Closed(close_kind) => close_messages(config, close_kind),
                NotificationType::Reopened => &config.messages_on_reopen,
            };

            let github_comment = match input.notification_type {
                NotificationType::Labeled => &config.github_comment,
                NotificationType::Unlabeled
                | NotificationType::Closed(_)
                | NotificationType::Reopened => &None,
            };

            let recipient = Recipient::Stream {
                id: config.zulip_stream,
                topic: &topic,
            };

            // Issue/PR authors/reviewers will receive a mention if the template has `{recipients}`.
            let recipients = &mut event.issue.assignees.clone();
            recipients.push(event.issue.user.clone());

            let mut msgs_sent = vec![];

            for msg in msgs {
                let msg = msg.replace("{number}", &event.issue.number.to_string());
                let msg = msg.replace("{title}", &event.issue.title);
                let msg = replace_team_to_be_nominated(&event.issue.labels, msg);
                let msg = msg.replace("{recipients}", &get_zulip_ids(ctx, recipients).await);

                let req = crate::zulip::MessageApiRequest {
                    recipient,
                    content: &msg,
                }
                .send(&ctx.zulip)
                .await;

                match req {
                    Err(err) => {
                        log::error!("Failed to send notification to Zulip {err}");
                    }
                    Ok(res) => {
                        msgs_sent.push(res);
                    }
                }
            }

            if msgs_sent.len() > 0
                && let Some(github_comment) = &github_comment
            {
                let github_comment =
                    github_comment.replace("{zulip_topic_url}", &recipient.url(&ctx.zulip));

                if let Err(err) = event.issue.post_comment(&ctx.github, &github_comment).await {
                    log::error!("failed to post github notification comment {err}");
                }

                if let Some(ref pin_message) = config.github_body_link_text {
                    let needle = format!("[{pin_message}](");
                    let message = format!("[{pin_message}]({})", recipient.url(&ctx.zulip));
                    if let Err(err) = pin_to_body(ctx, &event.issue, &needle, message).await {
                        log::error!("failed to edit PR description: {err}");
                    }
                }

                // If the Github issue has been closed with success, we can mark as resolved the Zulip thread.
                if matches!(input.notification_type, NotificationType::Closed(_))
                    && let Some(message_sent) = msgs_sent.first()
                {
                    if let Err(err) = ctx
                        .zulip
                        .resolve_topic(message_sent.message_id, &config.topic)
                        .await
                    {
                        log::error!("failed to resolve zulip topic `{}`: {err}", &config.topic)
                    }
                }
            }
        }
    }

    Ok(())
}

async fn get_zulip_ids(ctx: &Context, recipients: &[GitHubUser]) -> String {
    let gh_ids_fut = recipients
        .iter()
        .map(|recipient| async move { ctx.team.github_to_zulip_id(recipient.id).await });
    let zulip_ids = join_all(gh_ids_fut).await;

    let zulip_ids = zulip_ids
        .iter()
        .filter_map(|x| {
            if let Ok(id2) = x.as_ref()
                && let Some(id) = *id2
            {
                Some(format_zulip_mention(Mention::User(id), PingMode::Ping))
            } else {
                None
            }
        })
        .collect::<Vec<String>>();

    if !zulip_ids.is_empty() {
        zulip_ids.join(", ")
    } else {
        "".to_string()
    }
}

/// Replace the placeholder "{team}" with the correct team name
fn replace_team_to_be_nominated(labels: &[Label], msg: String) -> String {
    let teams = labels
        .iter()
        .map(|label| &label.name)
        .filter_map(|label| label.strip_prefix("T-"))
        .collect::<Vec<&str>>();

    // - If a single team label is found, replace the placeholder with that one
    // - If multiple team labels are found and one of them is "compiler", pick that one
    //   (currently the only team handling these Zulip notification)
    // - else, do nothing
    if let [team] = &*teams {
        msg.replace("{team}", team)
    } else if teams.contains(&"compiler") {
        msg.replace("{team}", "compiler")
    } else {
        msg
    }
}

#[test]
fn close_messages_uses_success_when_set() {
    use crate::config::NotifyZulipLabelConfig;

    let mut config = NotifyZulipLabelConfig {
        zulip_stream: 0,
        topic: "".to_string(),
        github_comment: None,
        messages_on_add: vec![],
        messages_on_remove: vec![],
        messages_on_close: vec!["generic".to_string()],
        messages_on_close_success: vec!["success".to_string()],
        messages_on_reopen: vec![],
        required_labels: vec![],
        excluded_labels: vec![],
        github_body_link_text: None,
    };

    assert_eq!(
        close_messages(&config, CloseKind::Success),
        ["success".to_string()]
    );
    assert_eq!(
        close_messages(&config, CloseKind::Other),
        ["generic".to_string()]
    );

    // With no success message, a successful close uses the generic list too.
    config.messages_on_close_success = vec![];
    assert_eq!(
        close_messages(&config, CloseKind::Success),
        ["generic".to_string()]
    );

    // With only a success message, other closes produce no message.
    config.messages_on_close = vec![];
    config.messages_on_close_success = vec!["success".to_string()];
    assert_eq!(
        close_messages(&config, CloseKind::Success),
        ["success".to_string()]
    );
    assert!(close_messages(&config, CloseKind::Other).is_empty());
}

#[test]
fn close_only_success_skips_other_closes() {
    use crate::config::Config;
    use crate::github::{Issue, IssueState};
    use crate::tests::github;
    use chrono::Utc;

    let config = toml::from_str::<Config>(
        r#"
        [notify-zulip."I-high"]
        zulip_stream = 0
        topic = "topic"
        message_on_close_success = "done"
        "#,
    )
    .unwrap()
    .notify_zulip
    .unwrap();

    let event = |issue: Issue| IssuesEvent {
        action: IssuesAction::Closed,
        issue,
        changes: None,
        before: None,
        after: None,
        repository: Default::default(),
        sender: github::default_test_user(),
    };
    let notifies = |issue: Issue| !parse_close_reopen_input(&event(issue), &config).is_empty();

    let mut completed = github::issue()
        .state(IssueState::Closed)
        .labels(vec!["I-high"])
        .call();
    completed.state_reason = Some(IssueStateReason::Completed);
    let mut not_planned = github::issue()
        .state(IssueState::Closed)
        .labels(vec!["I-high"])
        .call();
    not_planned.state_reason = Some(IssueStateReason::NotPlanned);
    let mut merged = github::issue()
        .state(IssueState::Closed)
        .pr(true)
        .labels(vec!["I-high"])
        .call();
    merged.merged_at = Some(Utc::now());
    let unmerged = github::issue()
        .state(IssueState::Closed)
        .pr(true)
        .labels(vec!["I-high"])
        .call();

    assert!(notifies(completed));
    assert!(!notifies(not_planned));
    assert!(notifies(merged));
    assert!(!notifies(unmerged));
}

#[test]
fn close_kind_is_success_or_other() {
    use crate::tests::github::issue;
    use chrono::Utc;

    let mut pr = issue().pr(true).call();
    assert_eq!(close_kind(&pr), CloseKind::Other);
    pr.merged_at = Some(Utc::now());
    assert_eq!(close_kind(&pr), CloseKind::Success);

    let mut i = issue().pr(false).call();
    assert_eq!(close_kind(&i), CloseKind::Other); // no reason sent
    i.state_reason = Some(IssueStateReason::Completed);
    assert_eq!(close_kind(&i), CloseKind::Success);
    i.state_reason = Some(IssueStateReason::NotPlanned);
    assert_eq!(close_kind(&i), CloseKind::Other);
}

#[test]
fn test_notification() {
    let mut msg = replace_team_to_be_nominated(&[], "Needs `I-{team}-nominated`?".to_string());
    assert!(msg.contains("Needs `I-{team}-nominated`?"), "{msg}");

    msg = replace_team_to_be_nominated(
        &[Label {
            name: "T-cooks".to_string(),
        }],
        "Needs `I-{team}-nominated`?".to_string(),
    );
    assert!(msg.contains("I-cooks-nominated"), "{msg}");

    msg = replace_team_to_be_nominated(
        &[
            Label {
                name: "T-compiler".to_string(),
            },
            Label {
                name: "T-libs".to_string(),
            },
            Label {
                name: "T-cooks".to_string(),
            },
        ],
        "Needs `I-{team}-nominated`?".to_string(),
    );
    assert!(msg.contains("I-compiler-nominated"), "{msg}");

    msg = replace_team_to_be_nominated(
        &[
            Label {
                name: "T-libs".to_string(),
            },
            Label {
                name: "T-cooks".to_string(),
            },
        ],
        "Needs `I-{team}-nominated`?".to_string(),
    );
    assert!(msg.contains("Needs `I-{team}-nominated`?"), "{msg}");
}
