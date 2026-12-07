use crate::github::{Comment, GitHubUser, Issue, Label, Repository};
use crate::handlers::Context;
use chrono::FixedOffset;
use octocrab::models::AppId;

/// An event triggered by a webhook.
#[derive(Debug)]
pub enum Event {
    /// A Git branch or tag is created.
    Create(CreateEvent),
    /// A comment on an issue or PR.
    ///
    /// Can be:
    /// - Regular comment on an issue or PR.
    /// - A PR review.
    /// - A comment on a PR review.
    ///
    /// These different scenarios are unified into the `IssueComment` variant
    /// when triagebot receives the corresponding webhook event.
    IssueComment(IssueCommentEvent),
    /// Activity on an issue or PR.
    Issue(IssuesEvent),
    /// One or more commits are pushed to a repository branch or tag.
    Push(PushEvent),
}

impl Event {
    pub fn repo(&self) -> &Repository {
        match self {
            Event::Create(event) => &event.repository,
            Event::IssueComment(event) => &event.repository,
            Event::Issue(event) => &event.repository,
            Event::Push(event) => &event.repository,
        }
    }

    pub fn issue(&self) -> Option<&Issue> {
        match self {
            Event::Create(_) => None,
            Event::IssueComment(event) => Some(&event.issue),
            Event::Issue(event) => Some(&event.issue),
            Event::Push(_) => None,
        }
    }

    /// This will both extract from `IssueComment` events but also `Issue` events
    pub fn comment_body(&self) -> Option<&str> {
        match self {
            Event::Create(_) => None,
            Event::Issue(e) => Some(&e.issue.body),
            Event::IssueComment(e) => Some(&e.comment.body),
            Event::Push(_) => None,
        }
    }

    /// This will both extract from `IssueComment` events but also `Issue` events
    pub fn comment_from(&self) -> Option<&str> {
        match self {
            Event::Create(_) => None,
            Event::Issue(e) => Some(&e.changes.as_ref()?.body.as_ref()?.from),
            Event::IssueComment(e) => Some(&e.changes.as_ref()?.body.as_ref()?.from),
            Event::Push(_) => None,
        }
    }

    /// This will check both `IssueComment` events but also `Issue` events
    pub fn has_comment_changed(&self) -> bool {
        match self {
            Event::Create(_) => false,
            Event::Issue(e) => e
                .changes
                .as_ref()
                .map_or(false, |changes| changes.has_comment_changed(&e.issue)),
            Event::IssueComment(e) => e
                .changes
                .as_ref()
                .map_or(false, |changes| changes.has_comment_changed(&e.issue)),
            Event::Push(_) => false,
        }
    }

    pub fn html_url(&self) -> Option<&str> {
        match self {
            Event::Create(_) => None,
            Event::Issue(e) => Some(&e.issue.html_url),
            Event::IssueComment(e) => Some(&e.comment.html_url),
            Event::Push(_) => None,
        }
    }

    pub fn user(&self) -> &GitHubUser {
        match self {
            Event::Create(e) => &e.sender,
            Event::Issue(e) => &e.issue.user,
            Event::IssueComment(e) => &e.comment.user,
            Event::Push(e) => &e.sender,
        }
    }

    /// Was this event performed by triagebot itself?
    /// Note that it only checks comments and issues events for now, not other kinds of events
    /// (for those it returns `false`).
    pub fn was_made_by_triagebot(&self, ctx: &Context) -> bool {
        if let Some(app_id) = ctx.github.app_id()
            && Some(app_id) == self.performed_by_gh_app()
        {
            true
        } else if self.user().login == ctx.username {
            true
        } else {
            false
        }
    }

    fn performed_by_gh_app(&self) -> Option<AppId> {
        match self {
            Event::IssueComment(e) => e.comment.performed_via_github_app.as_ref().map(|p| p.id),
            Event::Issue(e) => e.issue.performed_via_github_app.as_ref().map(|p| p.id),
            Event::Create(_) | Event::Push(_) => None,
        }
    }

    pub fn time(&self) -> Option<chrono::DateTime<FixedOffset>> {
        match self {
            Event::Create(_) => None,
            Event::Issue(e) => Some(e.issue.created_at.into()),
            Event::IssueComment(e) => e
                .comment
                .updated_at
                .or(e.comment.created_at)
                .map(Into::into),
            Event::Push(_) => None,
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct CreateEvent {
    pub ref_type: CreateKind,
    repository: Repository,
    sender: GitHubUser,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateKind {
    Branch,
    Tag,
}

#[derive(Debug, serde::Deserialize)]
pub struct PushEvent {
    /// The SHA of the most recent commit on `ref` after the push.
    pub after: String,
    /// The full git ref that was pushed.
    ///
    /// Example: `refs/heads/main` or `refs/tags/v3.14.1`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub repository: Repository,
    sender: GitHubUser,
}

/// The action that occurred in an org_block event.
#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrgBlockAction {
    /// User was banned
    Blocked,
    /// User was unbannded
    Unblocked,
}

/// Organization information from an org_block event.
#[derive(Debug, serde::Deserialize)]
pub struct Organization {
    pub login: String,
    pub id: u64,
}

/// Event triggered when a user is blocked or unblocked from an organization.
#[derive(Debug, serde::Deserialize)]
pub struct OrgBlockEvent {
    pub action: OrgBlockAction,
    pub blocked_user: GitHubUser,
    pub organization: Organization,
    pub sender: GitHubUser,
}

#[derive(PartialEq, Eq, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueCommentAction {
    Created,
    Edited,
    Deleted,
    Pinned,
    Unpinned,
}

#[derive(Debug, serde::Deserialize)]
pub struct IssueCommentEvent {
    pub action: IssueCommentAction,
    pub changes: Option<Changes>,
    pub issue: Issue,
    pub comment: Comment,
    pub repository: Repository,
}

#[derive(Debug, serde::Deserialize)]
pub struct IssuesEvent {
    #[serde(flatten)]
    pub action: IssuesAction,
    #[serde(alias = "pull_request")]
    pub issue: Issue,
    pub changes: Option<Changes>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub repository: Repository,
    /// The GitHub user that triggered the event.
    pub sender: GitHubUser,
}

impl IssuesEvent {
    pub fn has_base_changed(&self) -> bool {
        matches!(self.action, IssuesAction::Edited)
            && matches!(&self.changes, Some(changes) if changes.base.is_some())
    }
}

#[derive(PartialEq, Eq, Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum IssuesAction {
    Opened,
    Edited,
    Deleted,
    Transferred,
    Pinned,
    Unpinned,
    Closed,
    Reopened,
    Assigned {
        /// Github users assigned to the issue / pull request
        assignee: GitHubUser,
    },
    Unassigned {
        /// Github users removed from the issue / pull request
        assignee: GitHubUser,
    },
    Labeled {
        /// The label added from the issue
        label: Label,
    },
    Unlabeled {
        /// The label removed from the issue
        ///
        /// The `label` is `None` when a label is deleted from the repository.
        label: Option<Label>,
    },
    Locked,
    Unlocked,
    Milestoned,
    Demilestoned,
    ReviewRequested {
        /// The person requested to review the pull request
        ///
        /// This can be `None` when a review is requested for a team.
        requested_reviewer: Option<GitHubUser>,
    },
    ReviewRequestRemoved,
    ReadyForReview,
    Synchronize,
    ConvertedToDraft,
    AutoMergeEnabled,
    AutoMergeDisabled,
    Enqueued,
    Dequeued,
    Typed,
    Untyped,
    StatusChanged,
}

#[derive(Debug, serde::Deserialize)]
pub struct Changes {
    pub title: Option<ChangeInner>,
    pub body: Option<ChangeInner>,
    pub base: Option<BaseChange>,
}

#[derive(Debug, serde::Deserialize)]
pub struct ChangeInner {
    pub from: String,
}

#[derive(Debug, serde::Deserialize)]
pub struct BaseChange {
    pub r#ref: ChangeInner,
    pub sha: ChangeInner,
}

impl Changes {
    pub fn has_comment_changed(&self, issue: &Issue) -> bool {
        if let Some(body) = &self.body {
            // In theory if only the title is edited we don't get a `changes[body]` diff, but for some unknown reason
            // we get an empty `changes[body]` for issues. As a workaround when `body.from` is empty we also check the
            // presence of `changes[title]`, if it's present we consider that the body didn't actually changed.
            //
            // This is clearly a bug in GitHub side, they should only send us `changes[body]` if the body actually changed.
            //
            // This workaround is not perfect, as there is an edge-case when an issue is created without a body and whose
            // title and body are both updated at the same time from the API (as it's not possible via the Web UI).
            //
            // https://rust-lang.zulipchat.com/#narrow/channel/224082-triagebot/topic/separate.20title.20and.20description
            if body.from == "" && !issue.is_pr() {
                self.title.is_none()
            } else {
                true
            }
        } else {
            false
        }
    }
}

/// A pull request review event.
///
/// <https://docs.github.com/en/developers/webhooks-and-events/webhooks/webhook-events-and-payloads#pull_request_review>
#[derive(Debug, serde::Deserialize)]
pub struct PullRequestReviewEvent {
    pub action: PullRequestReviewAction,
    pub pull_request: Issue,
    pub review: Comment,
    pub changes: Option<Changes>,
    pub repository: Repository,
}

#[derive(PartialEq, Eq, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestReviewAction {
    Submitted,
    Edited,
    Dismissed,
}

#[derive(Debug, serde::Deserialize)]
pub struct PullRequestReviewComment {
    pub action: IssueCommentAction,
    pub changes: Option<Changes>,
    #[serde(rename = "pull_request")]
    pub issue: Issue,
    pub comment: Comment,
    pub repository: Repository,
}
