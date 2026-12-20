use anyhow::Context;
use chrono::Utc;
use octocrab::models::AppId;
use octocrab::models::issues::IssueStateReason;
use octocrab::models::pulls::MergeableState;
use reqwest::StatusCode;
use std::fmt;
use std::sync::OnceLock;
use tracing as log;
use url::Url;

use super::client::GithubClient;
use super::repos::{GitHubUser, Milestone, Repository};
use super::utils::{Selection, opt_string};
use crate::errors::{AssignmentError, UserError};
use crate::github::GithubCommit;
use crate::num;

/// An issue or pull request.
///
/// For convenience, since issues and pull requests share most of their
/// fields, this struct is used for both. The `pull_request` field can be used
/// to determine which it is. Some fields are only available on pull requests
/// (but not always, check the GitHub API for details).
#[derive(Debug, serde::Deserialize)]
pub struct Issue {
    pub number: u64,
    #[serde(deserialize_with = "opt_string")]
    pub body: String,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
    #[serde(default)]
    pub merged_at: Option<chrono::DateTime<Utc>>,
    /// The SHA for a merge commit.
    ///
    /// This field is complicated, see the [Pull Request
    /// docs](https://docs.github.com/en/rest/pulls/pulls#get-a-pull-request)
    /// for details.
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    pub title: String,
    /// The common URL for viewing this issue or PR.
    ///
    /// Example: `https://github.com/octocat/Hello-World/pull/1347`
    pub html_url: String,
    // User performing an `action` (or PR/issue author)
    pub user: GitHubUser,
    pub labels: Vec<Label>,
    // Users assigned to the issue/pr after `action` has been performed issue
    // (PR reviewers or issue assignees)
    // These are NOT the same as `IssueEvent.assignee`
    pub assignees: Vec<GitHubUser>,
    /// Indicator if this is a pull request.
    ///
    /// This is `Some` if this is a PR (as opposed to an issue). Note that
    /// this does not always get filled in by GitHub, and must be manually
    /// populated (because some webhook events do not set it).
    pub pull_request: Option<PullRequestDetails>,

    #[serde(default)]
    pub draft: bool,

    /// Number of comments
    pub comments: Option<u32>,

    /// Number of review comments
    ///
    /// This is only included in a reduced set of webhook events, such as
    /// `opened`, `synchronize`, `closed` and maybe others.
    #[serde(default)]
    pub review_comments: Option<u32>,

    /// The API URL for discussion comments.
    ///
    /// Example: `https://api.github.com/repos/octocat/Hello-World/issues/1347/comments`
    pub comments_url: String,
    /// The repository for this issue.
    ///
    /// Note that this is constructed via the [`Issue::repository`] method.
    /// It is not deserialized from the GitHub API.
    #[serde(skip)]
    pub repository: OnceLock<IssueRepository>,

    /// The base commit for a PR (the branch of the destination repo).
    #[serde(default)]
    pub base: Option<CommitBase>,
    /// The head commit for a PR (the branch from the source repo).
    #[serde(default)]
    pub head: Option<CommitBase>,
    /// Whether it is open or closed.
    pub state: IssueState,
    /// Reason for why the issue/PR was closed.
    #[serde(default)]
    pub state_reason: Option<IssueStateReason>,
    pub milestone: Option<Milestone>,
    /// Whether a PR has merge conflicts.
    pub mergeable: Option<bool>,
    /// The mergeable state (clean, blocked, unknown, ...)
    pub mergeable_state: Option<MergeableState>,

    /// How the author is associated with the repository
    pub author_association: AuthorAssociation,

    /// Was the issue action performed by a GitHub App?
    pub performed_via_github_app: Option<GithubAppMetaInfo>,
}

#[derive(PartialEq, Eq, Debug, Clone, Ord, PartialOrd, serde::Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, serde::Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    Closed,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct CommitBase {
    pub sha: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub repo: Option<Repository>,
}

/// An indicator used to differentiate between an issue and a pull request.
///
/// Some webhook events include a `pull_request` field in the Issue object,
/// and some don't. GitHub does include a few fields here, but they aren't
/// needed at this time (merged_at, diff_url, html_url, patch_url, url).
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(test, derive(Default))]
pub struct PullRequestDetails {
    /// This is a slot to hold the diff for a PR.
    ///
    /// This will be filled in only once as an optimization since multiple
    /// handlers want to see PR changes, and getting the diff can be
    /// expensive.
    #[serde(skip)]
    compare: tokio::sync::OnceCell<GithubCompare>,
}

impl PullRequestDetails {
    pub fn new() -> PullRequestDetails {
        PullRequestDetails {
            compare: tokio::sync::OnceCell::new(),
        }
    }
}

/// The return from GitHub compare API
#[derive(Debug, serde::Deserialize)]
pub struct GithubCompare<D = FileDiff> {
    /// The base commit of the PR
    pub base_commit: GithubCommit,
    /// The merge base commit
    ///
    /// See <https://git-scm.com/docs/git-merge-base> for more details
    pub merge_base_commit: GithubCommit,
    /// List of file differences
    pub files: Vec<D>,
    /// List of commits
    pub commits: Vec<GithubCommit>,
}

/// Representation of a diff to a single file.
#[derive(Debug, serde::Deserialize)]
pub struct FileDiff<P = String> {
    /// The fullname path of the file.
    pub filename: String,
    /// The previous fullname path of the file.
    #[serde(default)]
    pub previous_filename: Option<String>,
    /// The patch/diff for the file.
    ///
    /// Can be empty when there isn't any changes to the content of the file
    /// (like when a file is renamed without it's content being modified).
    #[serde(default)]
    pub patch: P,
}

impl Issue {
    pub fn repository(&self) -> &IssueRepository {
        self.repository.get_or_init(|| {
            // https://api.github.com/repos/rust-lang/rust/issues/69257/comments
            log::trace!("get repository for {}", self.comments_url);
            let url = url::Url::parse(&self.comments_url).unwrap();
            let mut segments = url.path_segments().unwrap();
            let _comments = segments.next_back().unwrap();
            let _number = segments.next_back().unwrap();
            let _issues_or_prs = segments.next_back().unwrap();
            let repository = segments.next_back().unwrap();
            let organization = segments.next_back().unwrap();
            IssueRepository {
                organization: organization.into(),
                repository: repository.into(),
            }
        })
    }

    pub fn global_id(&self) -> String {
        format!("{}#{}", self.repository(), self.number)
    }

    pub fn is_pr(&self) -> bool {
        self.pull_request.is_some()
    }

    pub fn is_open(&self) -> bool {
        self.state == IssueState::Open
    }

    pub async fn edit_body(&self, client: &GithubClient, body: &str) -> anyhow::Result<()> {
        let edit_url = self.repository().url(client, ["issues", num!(self.number)]);
        #[derive(serde::Serialize)]
        struct ChangedIssue<'a> {
            body: &'a str,
        }
        client
            .send_req(client.patch(edit_url).json(&ChangedIssue { body }))
            .await
            .context("failed to edit issue body")?;
        Ok(())
    }

    pub async fn edit_review(
        &self,
        client: &GithubClient,
        id: u64,
        new_body: &str,
    ) -> anyhow::Result<()> {
        let comment_url = self
            .repository()
            .url(client, ["pulls", num!(self.number), "reviews", num!(id)]);
        #[derive(serde::Serialize)]
        struct NewComment<'a> {
            body: &'a str,
        }
        client
            .send_req(client.put(comment_url).json(&NewComment { body: new_body }))
            .await
            .context("failed to edit review comment")?;
        Ok(())
    }

    pub async fn edit_review_comment(
        &self,
        client: &GithubClient,
        id: u64,
        new_body: &str,
    ) -> anyhow::Result<Comment> {
        let comment_url = self
            .repository()
            .url(client, ["pulls", "comments", num!(id)]);
        #[derive(serde::Serialize)]
        struct EditComment<'a> {
            body: &'a str,
        }
        let comment = client
            .json(
                client
                    .patch(comment_url)
                    .json(&EditComment { body: new_body }),
            )
            .await
            .context("failed to edit review comment")?;
        Ok(comment)
    }

    pub async fn remove_labels(
        &self,
        client: &GithubClient,
        labels: Vec<Label>,
    ) -> anyhow::Result<()> {
        log::info!("remove_labels from {}: {:?}", self.global_id(), labels);

        // Don't try to remove labels not already present on this issue.
        let labels = labels
            .into_iter()
            .filter(|l| self.contains_label(l))
            .collect::<Vec<_>>();

        log::info!(
            "remove_labels: {} filtered to {:?}",
            self.global_id(),
            labels
        );

        if labels.is_empty() {
            return Ok(());
        }

        // There is no API to remove all labels at once, so we issue as many
        // API requests are required in parallel.
        let requests = labels.into_iter().map(|label| async move {
            // DELETE /repos/:owner/:repo/issues/:number/labels/{name}
            let url = self
                .repository()
                .url(client, ["issues", num!(self.number), "labels", &label.name]);

            client
                .send_req(client.delete(url))
                .await
                .with_context(|| format!("failed to remove {label:?}"))
        });

        futures::future::try_join_all(requests).await?;

        Ok(())
    }

    pub async fn get_validated_labels(
        &self,
        client: &GithubClient,
        labels: Vec<String>,
    ) -> anyhow::Result<Vec<String>> {
        let mut unknown_labels = vec![];
        let mut known_labels = vec![];
        for label in labels {
            if self.repository().has_label(client, &label).await? {
                known_labels.push(label);
            } else {
                unknown_labels.push(label);
            }
        }

        if !unknown_labels.is_empty() {
            return Err(UserError::UnknownLabels {
                labels: unknown_labels,
            }
            .into());
        }
        Ok(known_labels)
    }

    pub async fn post_validated_labels(
        &self,
        client: &GithubClient,
        validated_labels: Vec<String>,
    ) -> anyhow::Result<()> {
        // POST /repos/:owner/:repo/issues/:number/labels
        // repo_url = https://api.github.com/repos/Codertocat/Hello-World
        let url = self
            .repository()
            .url(client, ["issues", num!(self.number), "labels"]);

        #[derive(serde::Serialize)]
        struct LabelsReq {
            labels: Vec<String>,
        }

        if validated_labels.is_empty() {
            return Ok(());
        }

        client
            .send_req(client.post(url).json(&LabelsReq {
                labels: validated_labels,
            }))
            .await
            .context("failed to add labels")?;
        Ok(())
    }

    pub async fn add_labels(
        &self,
        client: &GithubClient,
        labels: Vec<Label>,
    ) -> anyhow::Result<()> {
        log::info!("add_labels: {} +{:?}", self.global_id(), labels);

        // Don't try to add labels already present on this issue.
        let labels = labels
            .into_iter()
            .filter(|l| !self.contains_label(l))
            .map(|l| l.name)
            .collect::<Vec<_>>();

        if labels.is_empty() {
            return Ok(());
        }

        log::info!("add_labels: {} filtered to {:?}", self.global_id(), labels);

        let validated_labels = self.get_validated_labels(client, labels).await?;

        self.post_validated_labels(client, validated_labels).await?;
        Ok(())
    }

    pub fn labels(&self) -> &[Label] {
        &self.labels
    }

    pub fn contains_label(&self, label: &Label) -> bool {
        self.labels
            .iter()
            .any(|l| l.name.to_lowercase() == label.name.to_lowercase())
    }

    pub fn contain_assignee(&self, user: &str) -> bool {
        self.assignees
            .iter()
            .any(|a| a.login.to_lowercase() == user.to_lowercase())
    }

    pub async fn remove_assignees(
        &self,
        client: &GithubClient,
        selection: Selection<'_, str>,
    ) -> Result<(), AssignmentError> {
        log::info!("remove {:?} assignees for {}", selection, self.global_id());
        let url = self
            .repository()
            .url(client, ["issues", num!(self.number), "assignees"]);

        let assignees = match selection {
            Selection::All => self
                .assignees
                .iter()
                .map(|u| u.login.as_str())
                .collect::<Vec<_>>(),
            Selection::One(user) => vec![user],
            Selection::Except(user) => self
                .assignees
                .iter()
                .map(|u| u.login.as_str())
                .filter(|&u| u.to_lowercase() != user.to_lowercase())
                .collect::<Vec<_>>(),
        };

        #[derive(serde::Serialize)]
        struct AssigneeReq<'a> {
            assignees: &'a [&'a str],
        }

        client
            .send_req(client.delete(url).json(&AssigneeReq {
                assignees: &assignees[..],
            }))
            .await
            .map_err(AssignmentError::Other)?;

        Ok(())
    }

    pub async fn add_assignee(
        &self,
        client: &GithubClient,
        user: &str,
    ) -> Result<(), AssignmentError> {
        log::info!("add_assignee {} for {}", user, self.global_id());
        let url = self
            .repository()
            .url(client, ["issues", num!(self.number), "assignees"]);

        #[derive(serde::Serialize)]
        struct AssigneeReq<'a> {
            assignees: &'a [&'a str],
        }

        let result: Issue = client
            .json(client.post(url).json(&AssigneeReq { assignees: &[user] }))
            .await
            .map_err(AssignmentError::Other)?;

        // Invalid assignees are silently ignored. We can just check if the user is now
        // contained in the assignees list.
        let success = result
            .assignees
            .iter()
            .any(|u| u.login.as_str().to_lowercase() == user.to_lowercase());

        if success {
            Ok(())
        } else {
            Err(AssignmentError::InvalidAssignee)
        }
    }

    pub async fn set_assignee(
        &self,
        client: &GithubClient,
        user: &str,
    ) -> Result<(), AssignmentError> {
        log::info!("set_assignee for {} to {}", self.global_id(), user);
        self.add_assignee(client, user).await?;
        self.remove_assignees(client, Selection::Except(user))
            .await?;
        Ok(())
    }

    /// Sets the milestone of the issue or PR.
    ///
    /// This will create the milestone if it does not exist. The new milestone
    /// will start in the "open" state.
    pub async fn set_milestone(&self, client: &GithubClient, title: &str) -> anyhow::Result<()> {
        log::trace!(
            "Setting milestone for rust-lang/rust#{} to {}",
            self.number,
            title
        );

        let full_repo_name = self.repository().full_repo_name();
        let milestone = client
            .get_or_create_milestone(&full_repo_name, title, "open")
            .await?;

        client
            .set_milestone(&full_repo_name, &milestone, self.number)
            .await?;
        Ok(())
    }

    pub async fn close(&self, client: &GithubClient) -> anyhow::Result<()> {
        let edit_url = self.repository().url(client, ["issues", num!(self.number)]);
        #[derive(serde::Serialize)]
        struct CloseIssue<'a> {
            state: &'a str,
        }
        client
            .send_req(client.patch(edit_url).json(&CloseIssue { state: "closed" }))
            .await
            .context("failed to close issue")?;
        Ok(())
    }

    /// Returns the diff in this event, for Open and Synchronize events for now.
    ///
    /// Returns `None` if the issue is not a PR.
    pub async fn diff(&self, client: &GithubClient) -> anyhow::Result<Option<&[FileDiff]>> {
        Ok(self.compare(client).await?.map(|c| c.files.as_ref()))
    }

    /// Returns the comparison of this event (up to 300 files and a 1000 commits).
    ///
    /// Returns `None` if the issue is not a PR.
    pub async fn compare(&self, client: &GithubClient) -> anyhow::Result<Option<&GithubCompare>> {
        let Some(pr) = &self.pull_request else {
            return Ok(None);
        };
        let (before, after) = if let (Some(base), Some(head)) = (&self.base, &self.head) {
            (&base.sha, &head.sha)
        } else {
            return Ok(None);
        };

        let compare = pr
            .compare
            .get_or_try_init::<anyhow::Error, _, _>(|| async move {
                // Go through `GithubClient::compare` so that we also get the files that
                // GitHub's JSON API doesn't return (it caps at 300 files and omits the
                // `patch` of large files).
                client.compare(self.repository(), before, after).await
            })
            .await?;
        Ok(Some(compare))
    }

    /// Returns the commits from this pull request (no commits are returned if this `Issue` is not
    /// a pull request).
    pub async fn commits(&self, client: &GithubClient) -> anyhow::Result<Vec<GithubCommit>> {
        if !self.is_pr() {
            return Ok(vec![]);
        }

        let mut commits = Vec::new();
        let mut page: u32 = 1;
        loop {
            let url = self
                .repository()
                .url(client, ["pulls", num!(self.number), "commits"]);
            let req = client
                .get(url)
                .query(&[("page", num!(page)), ("per_page", "100")]);

            let new: Vec<_> = client.json(req).await?;
            if new.is_empty() {
                break;
            }
            commits.extend(new);

            page += 1;
        }
        Ok(commits)
    }

    /// Returns the GraphQL ID of this issue or pull-request.
    async fn graphql_issue_id(&self, client: &GithubClient) -> anyhow::Result<String> {
        let repo = self.repository();
        let mut issue_id = client
            .graphql_query(
                repo,
                "query($owner:String!, $repo:String!, $issueNum:Int!) {
                    repository(owner: $owner, name: $repo) {
                        issueOrPullRequest(number: $issueNum) {
                            ... on Issue {
                                id
                            }
                            ... on PullRequest {
                                id
                            }
                        }
                    }
                }
                ",
                serde_json::json!({
                    "owner": repo.organization,
                    "repo": repo.repository,
                    "issueNum": self.number,
                }),
            )
            .await?;
        let serde_json::Value::String(issue_id) =
            issue_id["data"]["repository"]["issueOrPullRequest"]["id"].take()
        else {
            anyhow::bail!("expected issue id, got {issue_id}");
        };
        Ok(issue_id)
    }

    /// Transfers this issue to the given repository.
    pub async fn transfer(
        &self,
        client: &GithubClient,
        owner: &str,
        repo: &str,
    ) -> anyhow::Result<()> {
        let issue_id = self.graphql_issue_id(client).await?;
        let repo_id = client.graphql_repo_id(owner, repo).await?;
        client
            .graphql_query(
                &IssueRepository::new(owner, repo),
                "mutation ($issueId: ID!, $repoId: ID!) {
                  transferIssue(
                    input: {createLabelsIfMissing: false, issueId: $issueId, repositoryId: $repoId}
                  ) {
                    issue {
                      id
                    }
                  }
                }",
                serde_json::json!({
                    "issueId": issue_id,
                    "repoId": repo_id,
                }),
            )
            .await?;
        Ok(())
    }

    /// Enable auto merge for this specific PR.
    pub async fn enable_auto_merge(&self, client: &GithubClient) -> anyhow::Result<()> {
        let pr_id = self.graphql_issue_id(client).await?;

        client
            .graphql_query(
                self.repository(),
                "mutation ($pullRequestId: ID!) {
                  enablePullRequestAutoMerge(input: { pullRequestId: $pullRequestId }) {
                    clientMutationId
                  }
                }",
                serde_json::json!({
                    "pullRequestId": pr_id,
                }),
            )
            .await?;

        Ok(())
    }

    /// Enqueues this pull request into the repository's merge queue.
    pub async fn enqueue_to_merge_queue(&self, client: &GithubClient) -> anyhow::Result<()> {
        let pr_id = self.graphql_issue_id(client).await?;

        client
            .graphql_query(
                self.repository(),
                "mutation ($pullRequestId: ID!) {
                  enqueuePullRequest(input: { pullRequestId: $pullRequestId }) {
                    clientMutationId
                  }
                }",
                serde_json::json!({
                    "pullRequestId": pr_id,
                }),
            )
            .await?;

        Ok(())
    }
}

const REVIEWS_PAGE_SIZE: usize = 100;

impl Issue {
    pub async fn get_review(
        &self,
        client: &GithubClient,
        review_id: u64,
    ) -> anyhow::Result<Comment> {
        let review_url = self.repository().url(
            client,
            ["pulls", num!(self.number), "reviews", num!(review_id)],
        );
        let review = client
            .json(client.get(review_url))
            .await
            .with_context(|| format!("unable to fetch review ({review_id})"))?;
        Ok(review)
    }

    pub async fn get_review_comment(
        &self,
        client: &GithubClient,
        review_comment_id: u64,
    ) -> anyhow::Result<Comment> {
        let review_comment_url = self
            .repository()
            .url(client, ["pulls", "comments", num!(review_comment_id)]);
        let review = client
            .json(client.get(review_comment_url))
            .await
            .with_context(|| format!("unable to fetch review comment ({review_comment_id})"))?;
        Ok(review)
    }

    pub async fn get_reviews(
        &self,
        client: &GithubClient,
        page: u32,
    ) -> anyhow::Result<Vec<Comment>> {
        let review_url = self
            .repository()
            .url(client, ["pulls", num!(self.number), "reviews"]);
        let req = client
            .get(review_url)
            .query(&[("per_page", num!(REVIEWS_PAGE_SIZE)), ("page", num!(page))]);
        let reviews: Vec<Comment> = client
            .json(req)
            .await
            .with_context(|| format!("unable to fetch reviews for {}", self.number))?;
        Ok(reviews)
    }

    pub fn get_all_reviews(
        &self,
        client: &GithubClient,
    ) -> impl futures::Stream<Item = anyhow::Result<Vec<Comment>>> {
        futures::stream::unfold(Some(1), move |page_state| async move {
            let current_page = page_state?;

            match self.get_reviews(client, current_page).await {
                Ok(reviews) => {
                    let next_state = if reviews.len() >= REVIEWS_PAGE_SIZE {
                        Some(current_page + 1)
                    } else {
                        None
                    };

                    Some((Ok(reviews), next_state))
                }
                Err(e) => Some((Err(e), None)), // Stop on error
            }
        })
    }
}

// Comments

#[derive(Debug, serde::Deserialize)]
pub struct GithubAppMetaInfo {
    pub id: AppId,
}

#[derive(Debug, serde::Deserialize)]
pub struct Comment {
    pub id: u64,
    pub node_id: String,
    #[serde(default)]
    pub in_reply_to_id: Option<u64>,
    #[serde(default)]
    pub pull_request_review_id: Option<u64>,
    #[serde(deserialize_with = "opt_string")]
    pub body: String,
    pub html_url: String,
    pub user: GitHubUser,
    #[serde(default, alias = "submitted_at")] // for pull-request review comments
    pub created_at: Option<chrono::DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<chrono::DateTime<Utc>>,
    #[serde(default, rename = "state")]
    pub pr_review_state: Option<PullRequestReviewState>,
    pub author_association: AuthorAssociation,
    pub performed_via_github_app: Option<GithubAppMetaInfo>,
}

#[derive(Debug, serde::Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestReviewState {
    #[serde(alias = "APPROVED")]
    Approved,
    #[serde(alias = "CHANGES_REQUESTED")]
    ChangesRequested,
    #[serde(alias = "COMMENTED")]
    Commented,
    #[serde(alias = "DISMISSED")]
    Dismissed,
    #[serde(alias = "PENDING")]
    Pending,
}

impl Issue {
    pub async fn get_comment(&self, client: &GithubClient, id: u64) -> anyhow::Result<Comment> {
        let comment_url = self
            .repository()
            .url(client, ["issues", "comments", num!(id)]);
        let comment = client.json(client.get(comment_url)).await?;
        Ok(comment)
    }

    pub async fn get_first100_comments(
        &self,
        client: &GithubClient,
    ) -> anyhow::Result<Vec<Comment>> {
        let mut comments_url = self
            .repository()
            .url(client, ["issues", num!(self.number), "comments"]);
        comments_url
            .query_pairs_mut()
            .append_pair("page", "1")
            .append_pair("per_page", "100");
        client.json::<Vec<Comment>>(client.get(comments_url)).await
    }

    pub async fn post_comment(&self, client: &GithubClient, body: &str) -> anyhow::Result<Comment> {
        #[derive(serde::Serialize)]
        struct PostComment<'a> {
            body: &'a str,
        }
        let comments_url = self
            .repository()
            .url(client, ["issues", num!(self.number), "comments"]);
        let comment = client
            .json(client.post(comments_url).json(&PostComment { body }))
            .await
            .context("failed to post comment")?;
        Ok(comment)
    }
}

// Author association

#[derive(Debug, serde::Deserialize, serde::Serialize, PartialEq)]
#[serde(transparent)]
pub struct AuthorAssociation(octocrab::models::AuthorAssociation);

impl AuthorAssociation {
    pub fn is_probably_first_timer(&self) -> bool {
        use octocrab::models::AuthorAssociation;

        // See https://github.com/llvm/llvm-project/blob/00062ed982256651a28187e865d6ae14e21d8395/.github/workflows/new-prs.yml#L22-L34
        // for why we are also checking None
        matches!(
            self.0,
            AuthorAssociation::FirstTimer
                | AuthorAssociation::FirstTimeContributor
                | AuthorAssociation::None
        )
    }

    pub fn is_org_member(&self) -> bool {
        use octocrab::models::AuthorAssociation;
        matches!(self.0, AuthorAssociation::Member | AuthorAssociation::Owner)
    }
}

impl From<octocrab::models::AuthorAssociation> for AuthorAssociation {
    fn from(value: octocrab::models::AuthorAssociation) -> Self {
        Self(value)
    }
}

// Hide comment

#[derive(Debug, serde::Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReportedContentClassifiers {
    Abuse,
    Duplicate,
    OffTopic,
    Outdated,
    Resolved,
    Spam,
}

impl Issue {
    pub async fn hide_comment(
        &self,
        client: &GithubClient,
        node_id: &str,
        reason: ReportedContentClassifiers,
    ) -> anyhow::Result<()> {
        client
            .graphql_query(
                self.repository(),
                "mutation($node_id: ID!, $reason: ReportedContentClassifiers!) {
                    minimizeComment(input: {subjectId: $node_id, classifier: $reason}) {
                        __typename
                    }
                }",
                serde_json::json!({
                    "node_id": node_id,
                    "reason": reason,
                }),
            )
            .await?;
        Ok(())
    }
}

// Lock

#[derive(Debug, serde::Deserialize, serde::Serialize, Eq, PartialEq)]
pub enum LockReason {
    #[serde(rename = "off-topic")]
    OffTopic,
    #[serde(rename = "too heated")]
    TooHeated,
    #[serde(rename = "resolved")]
    Resolved,
    #[serde(rename = "spam")]
    Spam,
}

impl Issue {
    /// Lock an issue with an optional reason.
    pub async fn lock(
        &self,
        client: &GithubClient,
        reason: Option<LockReason>,
    ) -> anyhow::Result<()> {
        let lock_url = self
            .repository()
            .url(client, ["issues", num!(self.number), "lock"]);
        #[derive(serde::Serialize)]
        struct LockReasonIssue {
            lock_reason: LockReason,
        }
        client
            .send_req({
                let req = client.put(lock_url);

                if let Some(lock_reason) = reason {
                    req.json(&LockReasonIssue { lock_reason })
                } else {
                    req
                }
            })
            .await
            .context("failed to lock issue")?;
        Ok(())
    }

    /// Unlock an issue.
    pub async fn unlock(&self, client: &GithubClient) -> anyhow::Result<()> {
        let lock_url = self
            .repository()
            .url(client, ["issues", num!(self.number), "lock"]);
        client
            .send_req(client.delete(lock_url))
            .await
            .context("failed to unlock issue")?;
        Ok(())
    }
}

// Pull-request files

#[derive(Debug, serde::Deserialize)]
pub struct PullRequestFile {
    pub sha: String,
    pub status: PullRequestFileStatus,
    pub filename: String,
    pub blob_url: String,
    pub additions: u64,
    pub deletions: u64,
    pub changes: u64,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestFileStatus {
    Added,
    Removed,
    Modified,
    Renamed,
    Copied,
    Changed,
    Unchanged,
}

impl Issue {
    pub async fn files(&self, client: &GithubClient) -> anyhow::Result<Vec<PullRequestFile>> {
        if !self.is_pr() {
            return Ok(vec![]);
        }

        let url = self
            .repository()
            .url(client, ["pulls", num!(self.number), "files"]);
        let req = client.get(url);
        client.json(req).await
    }
}

// Zulip <-> GitHub

/// Contains only the parts of `Issue` that are needed for turning the issue title into a Zulip
/// topic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZulipGitHubReference {
    pub number: u64,
    pub title: String,
    pub repository: IssueRepository,
}

impl ZulipGitHubReference {
    pub fn zulip_topic_reference(&self) -> String {
        let repo = &self.repository;
        if repo.organization == "rust-lang" {
            if repo.repository == "rust" {
                format!("#{}", self.number)
            } else {
                format!("{}#{}", repo.repository, self.number)
            }
        } else {
            format!("{}/{}#{}", repo.organization, repo.repository, self.number)
        }
    }
}

impl Issue {
    pub fn to_zulip_github_reference(&self) -> ZulipGitHubReference {
        ZulipGitHubReference {
            number: self.number,
            title: self.title.clone(),
            repository: self.repository().clone(),
        }
    }
}

// Issue repository

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRepository {
    pub organization: String,
    pub repository: String,
}

impl fmt::Display for IssueRepository {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", self.organization, self.repository)
    }
}

impl IssueRepository {
    pub fn new(owner: &str, name: &str) -> Self {
        Self {
            organization: owner.to_string(),
            repository: name.to_string(),
        }
    }

    pub(crate) fn url<'a, I>(&'a self, client: &GithubClient, segments: I) -> Url
    where
        I: IntoIterator<Item = &'a str>,
    {
        client.api_url_with_segments(
            ["repos", &self.organization, &self.repository]
                .into_iter()
                .chain(segments),
        )
    }

    pub(crate) fn full_repo_name(&self) -> String {
        format!("{}/{}", self.organization, self.repository)
    }

    pub(crate) async fn has_label(
        &self,
        client: &GithubClient,
        label: &str,
    ) -> anyhow::Result<bool> {
        let url = self.url(client, ["labels", label]);
        match client.send_req(client.get(url)).await {
            Ok(_) => Ok(true),
            Err(e) => {
                if e.downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.status() == Some(StatusCode::NOT_FOUND))
                {
                    Ok(false)
                } else {
                    Err(e)
                }
            }
        }
    }
}

// Collaborator permission

#[derive(Debug, serde::Deserialize)]
pub struct CollaboratorPermission {
    pub permission: GitHubPermission,
}

// https://docs.github.com/en/rest/collaborators/collaborators?apiVersion=2026-03-10#get-repository-permissions-for-a-user
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubPermission {
    Admin,
    Write,
    Read,
    None,
}

impl IssueRepository {
    pub(crate) async fn collaborator_permission(
        &self,
        client: &GithubClient,
        username: &str,
    ) -> anyhow::Result<CollaboratorPermission> {
        let url = self.url(client, ["collaborators", username, "permission"]);
        let permission = client.json(client.get(url)).await?;
        Ok(permission)
    }
}

impl GitHubPermission {
    pub fn has_write_permissions(&self) -> bool {
        match self {
            GitHubPermission::Admin | GitHubPermission::Write => true,
            GitHubPermission::Read | GitHubPermission::None => false,
        }
    }
}
