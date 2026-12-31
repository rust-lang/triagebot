//! Assignment messages functions and constants.
//!
//! This module contains the different constants and functions related
//! to assignment messages.

use crate::github::IssueRepository;

pub fn new_user_welcome_message(reviewer: &str, from_comment: bool) -> String {
    let assigned_by = if from_comment {
        format!("{reviewer} has been assigned")
    } else {
        format!("The Rust Project has assigned {reviewer}")
    };
    format!(
        "Thanks for the pull request, and welcome! \
{assigned_by} to review your changes, you should hear from them (or someone else) \
within the next two weeks."
    )
}

pub fn new_user_welcome_message_community_reviews(min_reviews: u8) -> String {
    format!(
        "Thanks for the pull request, and welcome!

You should hear from one of our reviewers after this PR gets at least {min_reviews} reviews from the community."
    )
}

pub fn returning_user_welcome_message_community_reviews(
    min_reviews: u8,
    repo: &IssueRepository,
    label: &str,
) -> String {
    format!(
        "Thanks for the pull request. A reviewer will take a look after it receives {min_reviews} community reviews.

In the meantime, we would highly appreciate if you could try to review any of [PRs waiting on community reviews](https://github.com/{repo}/issues?q=state%3Aopen%20label%3A{label}%20label%3AS-waiting-on-review)."
    )
}

/// Add contribution instructions and/or LLM policy URLs to the given `message`, if configured.
pub fn add_contribution_urls(
    message: &mut String,
    contributing_url: Option<&str>,
    llm_policy: Option<&str>,
) {
    let msg = match (contributing_url, llm_policy) {
        (Some(contrib), Some(llm)) => Some(format!(
            "Please see [the contribution instructions]({contrib}) and our [LLM policy]({llm}) for more information."
        )),
        (Some(contrib), None) => Some(format!(
            "Please see [the contribution instructions]({contrib}) for more information."
        )),
        (None, Some(llm)) => Some(format!(
            "Please see our [LLM policy]({llm}) for more information."
        )),
        (None, None) => None,
    };
    if let Some(msg) = msg {
        message.push_str("\n\n");
        message.push_str(&msg);
    }
}

pub fn welcome_with_reviewer(assignee: &str) -> String {
    format!("@{assignee} (or someone else)")
}

pub fn returning_user_welcome_message(assignee: &str, bot: &str) -> String {
    format!(
        "r? @{assignee}

{bot} has assigned @{assignee}.
They will have a look at your PR within the next two weeks and either review your PR or \
reassign to another reviewer.

Use `r?` to explicitly pick a reviewer"
    )
}

pub fn returning_user_welcome_message_no_reviewer(pr_author: &str) -> String {
    format!("@{pr_author}: no appropriate reviewer found, use `r?` to override")
}

pub fn returning_user_welcome_message_no_reviewer_community_reviews(pr_author: &str) -> String {
    format!(
        "@{pr_author}: no appropriate reviewer found for the project review, use `r?` to override"
    )
}

pub fn returning_user_assigned_message_community_reviews(assignee: &str, bot: &str) -> String {
    format!(
        "r? @{assignee}

{bot} has assigned @{assignee} for the project review.
They will have a look at your PR within the next two weeks and either review your PR or \
reassign to another reviewer.

Use `r?` to explicitly pick a reviewer"
    )
}

pub fn reviewer_off_rotation_message(username: &str) -> String {
    format!(
        r"`{username}` is not available for reviewing at the moment.

Please choose another assignee."
    )
}

pub fn reviewer_off_rotation_through_team_message(username: &str, team: &str) -> String {
    format!(
        r"`{username}` is not available for reviewing through the `{team}` team.

Please choose another assignee or assign the reviewer explicitly by using `r? @{username}`."
    )
}

pub fn reviewer_assigned_before(username: &str) -> String {
    format!(
        "Requested reviewer @{username} was already assigned before.

Please choose another assignee by using `r? @reviewer`."
    )
}

pub const WELCOME_WITHOUT_REVIEWER: &str = "a reviewer";

pub const REVIEWER_IS_PR_AUTHOR: &str = "Pull request author cannot be assigned as reviewer.


Please choose another assignee.";

pub const REVIEWER_ALREADY_ASSIGNED: &str =
    "Requested reviewer is already assigned to this pull request.

Please choose another assignee.";
