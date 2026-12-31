use std::sync::Arc;
use std::time::Instant;
use std::{fmt::Write, sync::LazyLock};

use anyhow::Context as _;
use axum::{
    body::Body,
    extract::{MatchedPath, Path, State, rejection::PathRejection},
    http::{HeaderValue, Request},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use hyper::{
    HeaderMap, StatusCode,
    header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, RETRY_AFTER},
};
use regex::Regex;

use crate::{
    cache,
    github::queries::issue_with_comments::{
        GitHubDiffSide, GitHubGraphQlComment, GitHubGraphQlReactionGroup, GitHubGraphQlReview,
        GitHubGraphQlReviewThread, GitHubGraphQlReviewThreadComment, GitHubIssueState,
        GitHubIssueStateReason, GitHubIssueWithComments, GitHubReviewState, GitHubSimplifiedUser,
    },
};
use crate::{
    errors::AppError,
    handlers::Context,
    utils::{immutable_headers, is_known_and_public_repo},
};

pub const GH_COMMENTS_ROUTE: &str = "/gh-comments/{owner}/{repo}/{issue}";
pub const GH_COMMENTS_ISSUES_ROUTE: &str = "/gh-comments/{owner}/{repo}/issues/{issue}";
pub const GH_COMMENTS_PULL_ROUTE: &str = "/gh-comments/{owner}/{repo}/pull/{pr}";

pub const STYLE_URL: &str = "/gh-comments/style@0.0.11.css";
pub const MARKDOWN_URL: &str = "/gh-comments/github-markdown@20260616.css";
pub const SELF_CONTAINED_URL: &str = "/gh-comments/self_contained@0.0.3.js";
pub const RELATIVE_TIME_ELEMENT_URL: &str = "/gh-comments/relative-time-element@5.3.1.js";

pub const GH_COMMENTS_CACHE_CAPACITY_BYTES: usize = 500 * 1024 * 1024; // 500 Mb

pub type GitHubCommentsCache = cache::LeastRecentlyUsedCache<(String, String, u64), CachedComments>;

pub struct CachedComments {
    estimated_size: usize,
    duration_secs: f64,
    issue_with_comments: GitHubIssueWithComments,
}

impl cache::EstimatedSize for CachedComments {
    fn estimated_size(&self) -> usize {
        self.estimated_size
    }
}

static GHOST_ACCOUNT: LazyLock<GitHubSimplifiedUser> = LazyLock::new(GitHubSimplifiedUser::default);

pub async fn gh_comments(
    Path(ref key @ (ref owner, ref repo, issue_id)): Path<(String, String, u64)>,
    State(ctx): State<Arc<Context>>,
) -> axum::response::Result<Response, AppError> {
    if !is_known_and_public_repo(&ctx, &owner, &repo).await? {
        return Ok((
            StatusCode::UNAUTHORIZED,
            format!("repository `{owner}/{repo}` is not part of the Rust Project team repos"),
        )
            .into_response());
    }

    let CachedComments {
        estimated_size: _,
        duration_secs,
        issue_with_comments,
    } = &*'comments: {
        if let Some(logs) = ctx.gh_comments.write().await.get(&key) {
            tracing::info!("gh_comments: cache hit for issue #{issue_id}");
            break 'comments logs;
        }

        tracing::info!("gh_comments: cache miss for issue #{issue_id}");

        let start = Instant::now();

        let mut issue_with_comments = ctx
            .github_aux
            .issue_with_comments(&owner, &repo, issue_id)
            .await
            .context("unable to fetch the issue/pull request and its comments")?;

        let duration = start.elapsed();
        let duration_secs = duration.as_secs_f64();

        // Filter-out reviews that either don't have a body or aren't linked by the first
        // comment of a review comments.
        //
        // We need to do that otherwise we will end up showing "intermediate" review when
        // someone reply in a review thread.
        if let (Some(reviews), Some(review_threads)) = (
            issue_with_comments.reviews.as_mut(),
            issue_with_comments.review_threads.as_ref(),
        ) {
            reviews.nodes.retain(|r| {
                !r.body_html.is_empty()
                    || review_threads
                        .nodes
                        .iter()
                        .any(|rt| rt.comments.nodes[0].pull_request_review.id == r.id)
            });
        }

        // Rough estimation of the byte size of the issue with comments
        let estimated_size: usize = std::mem::size_of::<GitHubIssueWithComments>()
            + issue_with_comments.url.len()
            + issue_with_comments.title.len()
            + issue_with_comments.body_html.len()
            + issue_with_comments.title_html.len()
            + issue_with_comments
                .comments
                .nodes
                .iter()
                .map(|c| {
                    std::mem::size_of::<GitHubGraphQlComment>()
                        + c.url.len()
                        + c.body_html.len()
                        + c.author
                            .as_ref()
                            .map(|a| a.login.len() + a.avatar_url.len())
                            .unwrap_or(0)
                })
                .sum::<usize>()
            + issue_with_comments.review_threads.as_ref().map_or(0, |rt| {
                rt.nodes
                    .iter()
                    .map(|rt| {
                        std::mem::size_of::<GitHubGraphQlReviewThread>()
                            + rt.path.len()
                            + rt.comments
                                .nodes
                                .iter()
                                .map(|c| {
                                    std::mem::size_of::<GitHubGraphQlReviewThreadComment>()
                                        + c.url.len()
                                        + c.body_html.len()
                                        + c.diff_hunk.len()
                                })
                                .sum::<usize>()
                    })
                    .sum::<usize>()
            })
            + issue_with_comments.reviews.as_ref().map_or(0, |r| {
                r.nodes
                    .iter()
                    .map(|_r| std::mem::size_of::<GitHubGraphQlReview>())
                    .sum::<usize>()
            });

        ctx.gh_comments.write().await.put(
            key.clone(),
            CachedComments {
                estimated_size,
                duration_secs,
                issue_with_comments,
            }
            .into(),
        )
    };

    let mut title = String::new();
    pulldown_cmark_escape::escape_html(&mut title, &issue_with_comments.title)?;

    let title_html = &issue_with_comments.title_html;

    let mut html = String::new();

    writeln!(
        html,
        r###"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>{title} - #{issue_id}</title>
  <link rel="icon" sizes="32x32" type="image/png" href="https://rust-lang.org/static/images/favicon-32x32.png">
  <link rel="stylesheet" href="{MARKDOWN_URL}" />
  <link rel="stylesheet" href="{STYLE_URL}" />
  <script src="{SELF_CONTAINED_URL}" data-to-remove-on-export></script>
  <script src="{RELATIVE_TIME_ELEMENT_URL}" type="module" data-to-remove-on-export></script>
  <script nonce="triagebot-gh-comments">
    const ISSUE_ID = {issue_id};
    document.addEventListener('DOMContentLoaded', function() {{
      document.getElementById('gh-comments-expand-threads-btn').addEventListener('click', () => {{
        document.querySelectorAll('[data-expandable]').forEach(details => {{
          details.open = true;
        }});
      }});
      document.getElementById('gh-comments-collapse-threads-btn').addEventListener('click', () => {{
        document.querySelectorAll('[data-expandable]').forEach(details => {{
          details.open = false;
        }});
      }});
      document.getElementById('gh-comments-reverse-toc-order-btn')?.addEventListener('click', () => {{
        var tocList = document.getElementById('toc-list');
        for (var i = 1; i < tocList.childNodes.length; i++) {{
          tocList.insertBefore(tocList.childNodes[i], tocList.firstChild);
        }}
      }});
      if (window.location.origin !== "null") {{
        document.querySelectorAll('.markdown-body a').forEach(link => {{
          const linkUrl = new URL(link.href, window.location.origin);
          const anchor = linkUrl.hash.slice(1);
          if (link.host === "github.com" && anchor) {{
            const target = document.getElementById(anchor);
            if (target) {{
              link.href = `#${{anchor}}`;
            }}
          }}
        }});
      }}
    }});
  </script>
</head>
<body>
"###
    )?;

    if let Some(review_threads) = issue_with_comments.review_threads.as_ref() {
        write!(
            html,
            r###"
            <input type="checkbox" id="toc-toggle" class="toc-toggle toc-desktop">

            <label for="toc-toggle" class="toc-toggle-label toc-desktop">
                <span></span>
            </label>

            <nav class="toc toc-desktop">
                <div class="toc-header">
                    Review Threads
                    <button id="gh-comments-reverse-toc-order-btn">⇅</button>
                </div>
                <ul class="toc-list" id="toc-list">"###
        )?;

        for (number, rt) in review_threads.nodes.iter().enumerate() {
            let Some(first_comment) = rt.comments.nodes.get(0) else {
                continue;
            };
            let id = extract_id_from_github_link(&first_comment.url);
            let author = &first_comment
                .author
                .as_ref()
                .unwrap_or(&GHOST_ACCOUNT)
                .login;
            let dt_human = first_comment.created_at.to_rfc2822();
            let dt_rfc3339 = first_comment.created_at.to_rfc3339();
            write!(
                html,
                r###"<li>
                    <a href="#{id}" class="toc-link">
                        <span>#{number} - {author}</span> - <relative-time datetime="{dt_rfc3339}" format="micro">{dt_human}</relative-time>
                    </a>
                </li>"###
            )?;
        }

        write!(html, r###"</ul></nav>"###)?;
    }

    write!(
        html,
        r###"<main class="comments-container">
<h1 class="title"><span class="markdown-body">{title_html}</span> <a class="github-link" href="https://github.com/{owner}/{repo}/issues/{issue_id}">{owner}/{repo}#{issue_id}</a></h1>
"###,
    )?;

    // Print the state
    writeln!(html, r##"<div class="meta-header">"##)?;

    let (state_class, state_text) = match issue_with_comments.state {
        GitHubIssueState::Open => ("badge-success", "Open"),
        GitHubIssueState::Closed => match issue_with_comments.state_reason {
            Some(GitHubIssueStateReason::Completed) => ("badge-done", "Closed"),
            Some(GitHubIssueStateReason::Duplicate) => ("badge-neutral", "Closed as duplicate"),
            Some(GitHubIssueStateReason::NotPlanned) => ("badge-neutral", "Closed as not planned"),
            Some(GitHubIssueStateReason::Reopened) | None => ("badge-danger", "Closed"),
        },
        GitHubIssueState::Merged => ("badge-done", "Merged"),
    };
    writeln!(
        html,
        r##"<div class="state-badge {state_class}">{state_text}</div>"##
    )?;

    // Print time and number of comments, reviews and review comments loaded
    if let (Some(reviews), Some(review_threads)) = (
        issue_with_comments.reviews.as_ref(),
        issue_with_comments.review_threads.as_ref(),
    ) {
        let count = issue_with_comments.comments.nodes.len()
            + reviews
                .nodes
                .iter()
                .filter(|r| !r.body_html.is_empty())
                .count()
            + review_threads
                .nodes
                .iter()
                .map(|n| n.comments.nodes.len())
                .sum::<usize>();
        writeln!(
            html,
            r###"<p>{count} comments and reviews loaded in {duration_secs:.2}s</p>"###,
        )?;
    } else {
        let comment_count = issue_with_comments.comments.nodes.len();

        writeln!(
            html,
            r###"<p>{comment_count} comments loaded in {duration_secs:.2}s</p>"###,
        )?;
    }
    writeln!(
        html,
        r#"<button id="gh-comments-export-btn" data-to-remove-on-export>Export</button>"#
    )?;
    writeln!(
        html,
        r#"<button id="gh-comments-expand-threads-btn">Expand threads</button>"#
    )?;
    writeln!(
        html,
        r#"<button id="gh-comments-collapse-threads-btn">Collapse threads</button>"#
    )?;
    writeln!(html, "</div>")?;

    // Print shortcut links for PRs
    if issue_with_comments.reviews.is_some() {
        let base = format!("https://github.com/{owner}/{repo}/pull/{issue_id}");
        writeln!(html, r##"<div class="meta-links">"##)?;
        write!(
            html,
            r##"<a class="github-link selected" href="{base}">Conversations</a>"##
        )?;
        write!(
            html,
            r##" · <a class="github-link" href="{base}/commits">Commits</a>"##
        )?;
        write!(
            html,
            r##" · <a class="github-link" href="{base}/checks">Checks</a>"##
        )?;
        write!(
            html,
            r##" · <a class="github-link" href="{base}/changes">Files changes</a>"##
        )?;
        writeln!(html, "</div>")?;
    }

    // Print issue/PR body
    write_comment_as_html(
        &mut html,
        &issue_with_comments.body_html,
        &issue_with_comments.url,
        issue_with_comments
            .author
            .as_ref()
            .unwrap_or(&GHOST_ACCOUNT),
        &issue_with_comments.created_at,
        &issue_with_comments.last_edited_at,
        &issue_with_comments.reactions,
        false,
        None,
    )?;

    if let (Some(reviews), Some(review_threads)) = (
        issue_with_comments.reviews.as_ref(),
        issue_with_comments.review_threads.as_ref(),
    ) {
        // A pull-request
        enum Item {
            Comment(usize, chrono::DateTime<Utc>),
            Review(usize, chrono::DateTime<Utc>),
        }

        // Create the timeline
        let mut timeline: Vec<_> = issue_with_comments
            .comments
            .nodes
            .iter()
            .enumerate()
            .map(|(i, c)| Item::Comment(i, c.created_at))
            .collect();
        timeline.extend(
            reviews
                .nodes
                .iter()
                .enumerate()
                .map(|(i, r)| Item::Review(i, r.submitted_at)),
        );
        timeline.sort_unstable_by_key(|i| match i {
            Item::Comment(_i, created_at) => *created_at,
            Item::Review(_i, submitted_at) => *submitted_at,
        });

        // Print the items
        for item in timeline {
            match item {
                Item::Comment(pos, _) => {
                    let comment = &issue_with_comments.comments.nodes[pos];

                    write_comment_as_html(
                        &mut html,
                        &comment.body_html,
                        &comment.url,
                        comment.author.as_ref().unwrap_or(&GHOST_ACCOUNT),
                        &comment.created_at,
                        &comment.last_edited_at,
                        &comment.reactions,
                        comment.is_minimized,
                        comment.minimized_reason.as_deref(),
                    )?;
                }
                Item::Review(pos, _) => {
                    let review = &reviews.nodes[pos];

                    write_review_as_html(
                        &mut html,
                        &review.body_html,
                        &review.url,
                        review.author.as_ref().unwrap_or(&GHOST_ACCOUNT),
                        review.state,
                        &review.submitted_at,
                        &review.last_edited_at,
                        &review.reactions,
                        review.is_minimized,
                        review.minimized_reason.as_deref(),
                    )?;

                    // Try to print the associated review threads
                    for review_thread in review_threads.nodes.iter().filter(|rt| {
                        matches!(
                            rt.comments.nodes.get(0),
                            Some(first_comment) if first_comment.pull_request_review.id == review.id
                        )
                    }) {
                        write_review_thread_as_html(
                            &mut html,
                            &review_thread.path,
                            review_thread.is_collapsed,
                            review_thread.is_resolved,
                            review_thread.is_outdated,
                            &review_thread.resolved_by,
                            review_thread
                                .comments
                                .nodes
                                .first()
                                .map(|first| first.diff_hunk.as_str())
                                .unwrap_or_default(),
                            DiffLineRange::new(
                                review_thread.start_diff_side,
                                review_thread.diff_side,
                                review_thread.original_start_line,
                                review_thread.original_line,
                            ),
                            &review_thread.comments.nodes,
                        )?;
                    }
                }
            }
        }
    } else {
        // An issue
        for comment in &issue_with_comments.comments.nodes {
            write_comment_as_html(
                &mut html,
                &comment.body_html,
                &comment.url,
                comment.author.as_ref().unwrap_or(&GHOST_ACCOUNT),
                &comment.created_at,
                &comment.last_edited_at,
                &comment.reactions,
                comment.is_minimized,
                comment.minimized_reason.as_deref(),
            )?;
        }
    }

    writeln!(html, r###"</main></body>"###).unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=30"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'nonce-triagebot-gh-comments' 'self'; style-src 'self' 'unsafe-inline'; img-src * data:",
        ),
    );

    Ok((StatusCode::OK, headers, html).into_response())
}

pub async fn style_css() -> impl IntoResponse {
    const STYLE_CSS: &str = include_str!("gh_comments/style.css");

    (immutable_headers("text/css; charset=utf-8"), STYLE_CSS)
}

pub async fn markdown_css() -> impl IntoResponse {
    const MARKDOWN_CSS: &str = include_str!("gh_comments/github-markdown@20260117.css");

    (immutable_headers("text/css; charset=utf-8"), MARKDOWN_CSS)
}

pub async fn self_contained_js() -> impl IntoResponse {
    const SELF_CONTAINED_JS: &str = include_str!("gh_comments/self_contained.js");

    (
        immutable_headers("text/javascript; charset=utf-8"),
        SELF_CONTAINED_JS,
    )
}

pub async fn relative_time_element_js() -> impl IntoResponse {
    const RELATIVE_TIME_ELEMENT_JS: &str =
        include_str!("gh_comments/relative-time-element@5.3.1.js");

    (
        immutable_headers("text/javascript; charset=utf-8"),
        RELATIVE_TIME_ELEMENT_JS,
    )
}

fn write_comment_as_html(
    buffer: &mut String,
    body_html: &str,
    comment_url: &str,
    author: &GitHubSimplifiedUser,
    created_at: &chrono::DateTime<Utc>,
    last_edited_at: &Option<chrono::DateTime<Utc>>,
    reaction_groups: &[GitHubGraphQlReactionGroup],
    minimized: bool,
    minimized_reason: Option<&str>,
) -> anyhow::Result<()> {
    let author_url = &author.url;
    let author_login = &author.login;
    let author_avatar_url = &author.avatar_url;
    let author_avatar_extra_class = avatar_extra_class(&author.type_);
    let created_at_rfc3339 = created_at.to_rfc3339();
    let id = extract_id_from_github_link(comment_url);

    if minimized && let Some(minimized_reason) = minimized_reason {
        writeln!(
            buffer,
            r###"
    <div class="comment-wrapper">
      <a href="{author_url}" target="_blank" class="desktop">
        <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class}">
      </a>
      
      <details id="{id}" class="comment">
        <summary class="comment-header">
          <div class="author-info desktop">
            <a href="{author_url}" target="_blank">{author_login}</a>
            <span> <relative-time datetime="{created_at_rfc3339}">{created_at}</relative-time></span><span> · hidden as {minimized_reason}</span>
          </div>

          <div class="author-mobile">
            <a href="{author_url}" target="_blank">
              <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class}">
            </a>
            <div class="author-info">
              <a href="{author_url}" target="_blank" class="author-info-name">{author_login}</a>
              <a href="#{id}"> <relative-time datetime="{created_at_rfc3339}">{created_at}</relative-time></a><span> · hidden as {minimized_reason}</span>
            </div>
          </div>

          <span style="flex:1"></span>
          <span class="fold-indicator"></span>
          <a href="{comment_url}" target="_blank" class="github-link">View on GitHub</a>
        </summary>

        <div class="comment-body markdown-body">
          {body_html}
        </div>
"###
        )?;
        write_reaction_groups_as_html(buffer, reaction_groups)?;
        writeln!(buffer, "</details></div>")?;
    } else {
        let edited = if last_edited_at.is_some() {
            "<span> · edited</span>"
        } else {
            ""
        };

        writeln!(
            buffer,
            r###"
    <div class="comment-wrapper">
      <a href="{author_url}" target="_blank" class="desktop">
        <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class}">
      </a>

      <div id="{id}" class="comment">
        <div class="comment-header">
          <div class="author-info desktop">
            <a href="{author_url}" target="_blank" class="author-info-name">{author_login}</a>
            <a href="#{id}"> <relative-time datetime="{created_at_rfc3339}">{created_at}</relative-time></a>{edited}
          </div>

          <div class="author-mobile">
            <a href="{author_url}" target="_blank">
              <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class}">
            </a>
            <div class="author-info">
              <a href="{author_url}" target="_blank" class="author-info-name">{author_login}</a>
              <a href="#{id}"> <relative-time datetime="{created_at_rfc3339}">{created_at}</relative-time></a>{edited}
            </div>
          </div>

          <a href="{comment_url}" target="_blank" class="github-link">View on GitHub</a>
        </div>

        <div class="comment-body markdown-body">
          {body_html}
        </div>
"###
        )?;
        write_reaction_groups_as_html(buffer, reaction_groups)?;
        writeln!(buffer, "</div></div>")?;
    }

    Ok(())
}

fn write_review_as_html(
    buffer: &mut String,
    body_html: &str,
    review_url: &str,
    author: &GitHubSimplifiedUser,
    state: GitHubReviewState,
    submitted_at: &chrono::DateTime<Utc>,
    last_edited_at: &Option<chrono::DateTime<Utc>>,
    reaction_groups: &[GitHubGraphQlReactionGroup],
    minimized: bool,
    minimized_reason: Option<&str>,
) -> anyhow::Result<()> {
    let author_url = &author.url;
    let author_login = &author.login;
    let author_avatar_url = &author.avatar_url;
    let author_avatar_extra_class = avatar_extra_class(&author.type_);
    let submitted_at_rfc3339 = submitted_at.to_rfc3339();
    let id = extract_id_from_github_link(review_url);

    let (badge_color, badge_svg) = match state {
        GitHubReviewState::Approved => {
            // https://primer.github.io/octicons/check-16
            (
                "badge-success",
                r##"<svg class="octicon" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16"><path d="M13.78 4.22a.75.75 0 0 1 0 1.06l-7.25 7.25a.75.75 0 0 1-1.06 0L2.22 9.28a.751.751 0 0 1 .018-1.042.751.751 0 0 1 1.042-.018L6 10.94l6.72-6.72a.75.75 0 0 1 1.06 0Z"></path></svg>"##,
            )
        }
        GitHubReviewState::ChangesRequested => {
            // https://primer.github.io/octicons/file-diff-16
            (
                "badge-danger",
                r##"<svg class="octicon" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16"><path d="M1 1.75C1 .784 1.784 0 2.75 0h7.586c.464 0 .909.184 1.237.513l2.914 2.914c.329.328.513.773.513 1.237v9.586A1.75 1.75 0 0 1 13.25 16H2.75A1.75 1.75 0 0 1 1 14.25Zm1.75-.25a.25.25 0 0 0-.25.25v12.5c0 .138.112.25.25.25h10.5a.25.25 0 0 0 .25-.25V4.664a.25.25 0 0 0-.073-.177l-2.914-2.914a.25.25 0 0 0-.177-.073ZM8 3.25a.75.75 0 0 1 .75.75v1.5h1.5a.75.75 0 0 1 0 1.5h-1.5v1.5a.75.75 0 0 1-1.5 0V7h-1.5a.75.75 0 0 1 0-1.5h1.5V4A.75.75 0 0 1 8 3.25Zm-3 8a.75.75 0 0 1 .75-.75h4.5a.75.75 0 0 1 0 1.5h-4.5a.75.75 0 0 1-.75-.75Z"></path></svg>"##,
            )
        }
        GitHubReviewState::Dismissed | GitHubReviewState::Commented => {
            // https://primer.github.io/octicons/eye-16
            (
                "",
                r##"<svg class="octicon" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16"><path d="M8 2c1.981 0 3.671.992 4.933 2.078 1.27 1.091 2.187 2.345 2.637 3.023a1.62 1.62 0 0 1 0 1.798c-.45.678-1.367 1.932-2.637 3.023C11.67 13.008 9.981 14 8 14c-1.981 0-3.671-.992-4.933-2.078C1.797 10.83.88 9.576.43 8.898a1.62 1.62 0 0 1 0-1.798c.45-.677 1.367-1.931 2.637-3.022C4.33 2.992 6.019 2 8 2ZM1.679 7.932a.12.12 0 0 0 0 .136c.411.622 1.241 1.75 2.366 2.717C5.176 11.758 6.527 12.5 8 12.5c1.473 0 2.825-.742 3.955-1.715 1.124-.967 1.954-2.096 2.366-2.717a.12.12 0 0 0 0-.136c-.412-.621-1.242-1.75-2.366-2.717C10.824 4.242 9.473 3.5 8 3.5c-1.473 0-2.825.742-3.955 1.715-1.124.967-1.954 2.096-2.366 2.717ZM8 10a2 2 0 1 1-.001-3.999A2 2 0 0 1 8 10Z"></path></svg>"##,
            )
        }
    };

    let state_message = match state {
        GitHubReviewState::Commented => "commented",
        GitHubReviewState::Approved => "approved",
        GitHubReviewState::ChangesRequested => "requested changes",
        GitHubReviewState::Dismissed => "dismissed review",
    };

    writeln!(
        buffer,
        r###"
    <div id="{id}" class="review">
      <a href="{author_url}" target="_blank">
        <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class}">
      </a>
      
      <div class="review-header">
        <div class="review-badge {badge_color}">{badge_svg}</div>
        <div class="author-info">
          <a href="{author_url}" target="_blank" class="author-info-name">{author_login}</a>
          <a href="#{id}">{state_message} <relative-time datetime="{submitted_at_rfc3339}">{submitted_at}</relative-time></a>
        </div>
      </div>
    </div>
"###
    )?;

    if !body_html.is_empty() {
        if minimized && let Some(minimized_reason) = minimized_reason {
            writeln!(
                buffer,
                r###"
    <div class="comment-wrapper">
      <div class="avatar desktop"></div>
      <details class="comment">
        <summary class="comment-header">
          <div class="author-info">
            <a href="{author_url}" target="_blank">{author_login}</a>
            <span>left a comment · hidden as {minimized_reason}</span>
          </div>

          <a href="{review_url}" target="_blank" class="github-link">View on GitHub</a>
        </summary>

        <div class="comment-body markdown-body">
          {body_html}
        </div>
"###
            )?;
            write_reaction_groups_as_html(buffer, reaction_groups)?;
            writeln!(buffer, "</details></div>")?;
        } else {
            let edited = if last_edited_at.is_some() {
                "<span> · edited</span>"
            } else {
                ""
            };

            writeln!(
                buffer,
                r###"
    <div class="comment-wrapper">
      <div class="avatar desktop"></div>
      <div class="comment">
        <div class="comment-header">
          <div class="author-info">
            <a href="{author_url}" target="_blank">{author_login}</a>
            <span>left a comment</span>{edited}
          </div>

          <a href="{review_url}" target="_blank" class="github-link">View on GitHub</a>
        </div>

        <div class="comment-body markdown-body">
          {body_html}
        </div>
"###
            )?;
            write_reaction_groups_as_html(buffer, reaction_groups)?;
            writeln!(buffer, "</div></div>")?;
        }
    }

    Ok(())
}

fn write_review_thread_as_html(
    buffer: &mut String,
    path: &str,
    is_collapsed: bool,
    is_resolved: bool,
    is_outdated: bool,
    resolved_by: &Option<GitHubSimplifiedUser>,
    diff_hunk: &str,
    range: Option<DiffLineRange>,
    comments: &[GitHubGraphQlReviewThreadComment],
) -> anyhow::Result<()> {
    let mut path_html = String::new();
    pulldown_cmark_escape::escape_html(&mut path_html, &path)?;

    let open = if is_collapsed { "" } else { "open" };
    let default_open = !is_collapsed;
    let status = if is_outdated {
        " · outdated"
    } else if is_resolved {
        " · resolved"
    } else {
        ""
    };
    let resolved_indicator = if is_resolved {
        r#"<span class="resolved-indicator"></span>"#
    } else {
        ""
    };

    writeln!(
        buffer,
        r###"
      <details class="review-thread" data-expandable="{default_open}" {open}>
        <summary class="review-thread-header">
            <span><span class="indicator"></span>{path_html}{status}</span><span style="flex:1"></span><span class="fold-indicator"></span>{resolved_indicator} 
        </summary>

        <div class="review-thread-comments">
"###
    )?;

    let diff_lines = parse_diff_hunk_and_relevant_lines(diff_hunk, range);
    write_diff_hunk_as_html(buffer, &diff_lines)?;

    for comment in comments {
        let author = comment.author.as_ref().unwrap_or(&GHOST_ACCOUNT);
        let author_url = &author.url;
        let author_login = &author.login;
        let author_avatar_url = &author.avatar_url;
        let author_avatar_extra_class = avatar_extra_class(&author.type_);
        let created_at = &comment.created_at;
        let created_at_rfc3339 = comment.created_at.to_rfc3339();
        let body_html = &comment.body_html;
        let comment_url = &comment.url;
        let reaction_groups = &*comment.reactions;
        let id = extract_id_from_github_link(comment_url);

        let edited = if comment.last_edited_at.is_some() {
            "<span> · edited</span>"
        } else {
            ""
        };

        writeln!(
            buffer,
            r###"
      <div id="{id}" class="review-thread-comment">
          <div class="review-thread-comment-header">
            <div class="author-info">
              <a href="{author_url}" target="_blank">
                <img src="{author_avatar_url}" alt="{author_login} Avatar" class="avatar {author_avatar_extra_class} avatar-small">
              </a>
              <a href="{author_url}" target="_blank" class="author-info-name">{author_login}</a>
              <a href="#{id}"> <relative-time datetime="{created_at_rfc3339}">{created_at}</relative-time></a>{edited}
            </div>
            <a href="{comment_url}" target="_blank" class="github-link">View on GitHub</a>
          </div>
          
          <div class="review-thread-comment-body markdown-body">
            {body_html}
          </div>
"###
        )?;
        write_reaction_groups_as_html(buffer, reaction_groups)?;
        writeln!(buffer, "</div>")?;
    }

    if let Some(resolved_by) = resolved_by {
        let login = &resolved_by.login;

        writeln!(
            buffer,
            r#"<div class="review-thread-resolved"><b>{login}</b> marked this conversation as resolved.</div>"#,
        )?;
    }

    writeln!(
        buffer,
        r###"
        </div>
      </details>
"###
    )?;

    Ok(())
}

fn write_diff_hunk_as_html(buffer: &mut String, diff_lines: &[DiffLine]) -> anyhow::Result<()> {
    if diff_lines.is_empty() {
        return Ok(());
    }

    write!(buffer, r###"<table class="review-thread-diff">"###)?;

    for line in diff_lines {
        let row_class = match line.0 {
            DiffLineNumber::Change(ChangeLineNumber::Added(_)) => "blob-code-addition",
            DiffLineNumber::Change(ChangeLineNumber::Removed(_)) => "blob-code-deletion",
            DiffLineNumber::Unchanged { .. } => "blob-code-context",
        };

        let mut content_html = String::new();
        pulldown_cmark_escape::escape_html(&mut content_html, line.1)?;

        write!(
            buffer,
            "<tr class='{row_class}'>
                <td class='line-num'>{}</td>
                <td class='line-num'>{}</td>
                <td class='blob-code'><code>{}</code></td>
            </tr>",
            line.0.left().map(|n| n.to_string()).unwrap_or_default(),
            line.0.right().map(|n| n.to_string()).unwrap_or_default(),
            content_html
        )?;
    }

    write!(buffer, "</table>")?;

    Ok(())
}

fn write_reaction_groups_as_html(
    buffer: &mut String,
    reaction_groups: &[GitHubGraphQlReactionGroup],
) -> anyhow::Result<()> {
    let any_reactions = reaction_groups.iter().any(|rg| rg.reactors.total_count > 0);

    if any_reactions {
        writeln!(buffer, r##"<div class="reactions">"##)?;

        for reaction_group in reaction_groups {
            let total_count = reaction_group.reactors.total_count;

            if total_count == 0 {
                continue;
            }

            use crate::github::queries::issue_with_comments::GitHubGraphQlReactionContent::*;
            let (emoji, emoji_desc) = match reaction_group.content {
                ThumbsUp => ("👍", "thumbs up"),
                ThumbsDown => ("👎", "thumbs down"),
                Laugh => ("😄", "laugh"),
                Hooray => ("🎉", "hooray"),
                Confused => ("😕", "confused"),
                Heart => ("❤️", "heart"),
                Rocket => ("🚀", "rocket"),
                Eyes => ("👀", "eyes"),
            };

            let title = {
                let users = reaction_group
                    .reactors
                    .nodes
                    .iter()
                    .flatten()
                    .filter_map(|r| r.login.as_deref())
                    .collect::<Vec<_>>();
                let left = total_count.saturating_sub(users.len() as u32);

                let users = users.join(", ");
                let reacted = if left == 0 {
                    format!("{users} reacted with {emoji_desc} emoji")
                } else {
                    format!("{users} and {left} users reacted with {emoji_desc} emoji")
                };

                let mut title = String::new();
                pulldown_cmark_escape::escape_html(&mut title, &reacted)?;
                title
            };

            write!(
                buffer,
                r##"<button class="reaction" disabled="disabled" title="{title}">{emoji}<span class="reaction-number">{total_count}</span></button>"##
            )?;
        }

        writeln!(buffer, r##"</div>"##)?;
    }

    Ok(())
}

#[derive(Debug, Copy, Clone)]
enum ChangeLineNumber {
    Removed(usize),
    Added(usize),
}

impl ChangeLineNumber {
    fn from_line_and_side(
        line: Option<usize>,
        side: Option<GitHubDiffSide>,
    ) -> Option<ChangeLineNumber> {
        match (line, side) {
            (Some(line), Some(GitHubDiffSide::Left)) => Some(ChangeLineNumber::Removed(line)),
            (Some(line), Some(GitHubDiffSide::Right)) => Some(ChangeLineNumber::Added(line)),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum DiffLineNumber {
    Change(ChangeLineNumber),
    Unchanged { left: usize, right: usize },
}

impl DiffLineNumber {
    fn left(&self) -> Option<usize> {
        match *self {
            DiffLineNumber::Change(ChangeLineNumber::Removed(left))
            | DiffLineNumber::Unchanged { left, .. } => Some(left),
            _ => None,
        }
    }

    fn right(&self) -> Option<usize> {
        match *self {
            DiffLineNumber::Change(ChangeLineNumber::Added(right))
            | DiffLineNumber::Unchanged { right, .. } => Some(right),
            _ => None,
        }
    }
}

impl PartialEq<ChangeLineNumber> for DiffLineNumber {
    fn eq(&self, other: &ChangeLineNumber) -> bool {
        use {ChangeLineNumber::*, DiffLineNumber::*};
        match *other {
            Removed(other_left) => {
                matches!(*self, Change(Removed(left)) | Unchanged { left, ..} if left == other_left )
            }
            Added(other_right) => {
                matches!(*self, Change(Added(right)) | Unchanged { right, ..} if right == other_right )
            }
        }
    }
}

#[derive(Debug)]
enum DiffLineRange {
    Single(ChangeLineNumber),
    Range {
        start: ChangeLineNumber,
        end: ChangeLineNumber,
    },
}

impl DiffLineRange {
    fn new(
        start_side: Option<GitHubDiffSide>,
        end_side: GitHubDiffSide,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Option<Self> {
        let end = ChangeLineNumber::from_line_and_side(end_line, Some(end_side))?;
        Some(
            match ChangeLineNumber::from_line_and_side(start_line, start_side) {
                Some(start) => Self::Range { start, end },
                None => Self::Single(end),
            },
        )
    }
}

#[derive(Debug)]
struct DiffLine<'s>(DiffLineNumber, &'s str);

fn parse_diff_hunk_and_relevant_lines(
    hunk: &str,
    range: Option<DiffLineRange>,
) -> Vec<DiffLine<'_>> {
    let lines: Vec<&str> = hunk.lines().collect();

    let (Some(range), [_, ..]) = (range, &lines[..]) else {
        return vec![];
    };

    static HUNK_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"@@ \-(\d+),?\d* \+(\d+),?\d* @@").unwrap());

    let Some(caps) = HUNK_RE.captures(lines[0]) else {
        return vec![];
    };

    let mut old_count = caps[1].parse::<usize>().unwrap_or(0);
    let mut new_count = caps[2].parse::<usize>().unwrap_or(0);

    let next_line = |count: &mut usize| {
        let c = *count;
        *count += 1;
        c
    };

    let mut diff_lines = Vec::from_iter(lines.iter().skip(1).map(|line| {
        use {ChangeLineNumber::*, DiffLineNumber::*};
        if let Some(stripped) = line.strip_prefix('+') {
            DiffLine(Change(Added(next_line(&mut new_count))), stripped)
        } else if let Some(stripped) = line.strip_prefix('-') {
            DiffLine(Change(Removed(next_line(&mut old_count))), stripped)
        } else {
            // Strip a space if it exists, otherwise keep the line as-is
            let stripped = line.strip_prefix(' ').unwrap_or(line);
            DiffLine(
                Unchanged {
                    left: next_line(&mut old_count),
                    right: next_line(&mut new_count),
                },
                stripped,
            )
        }
    }));

    let find_ix = |lines: &[DiffLine], c: ChangeLineNumber| -> Option<usize> {
        lines.iter().rposition(|DiffLine(n, _)| *n == c)
    };

    let (start_ix, end_ix);
    match range {
        DiffLineRange::Single(change_line_number) => {
            if let Some(e) = find_ix(&diff_lines, change_line_number) {
                end_ix = e;
            } else {
                return vec![];
            }
            // for non-range positions, GitHub displays (up to) 3 previous lines
            start_ix = end_ix.saturating_sub(3);
        }
        DiffLineRange::Range { start, end } => {
            if let Some(e) = find_ix(&diff_lines, end)
                && let Some(s) = find_ix(&diff_lines[..=e], start)
            {
                (start_ix, end_ix) = (s, e)
            } else {
                return vec![];
            }
        }
    }

    diff_lines.drain(..start_ix);
    diff_lines.truncate(end_ix + 1 - start_ix);

    diff_lines
}

fn extract_id_from_github_link(url: &str) -> &str {
    url.rfind('#').map(|pos| &url[pos + 1..]).unwrap_or("")
}

fn avatar_extra_class(type_: &str) -> &str {
    if type_ == "Bot" { "avatar-bot" } else { "" }
}

fn is_valid_owner(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_valid_repo(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
}

pub async fn ratelimit_fallback(
    matched_path: MatchedPath,
    path: Result<Path<(String, String, u64)>, PathRejection>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let category = match matched_path.as_str() {
        GH_COMMENTS_ROUTE | GH_COMMENTS_ISSUES_ROUTE => "issues",
        GH_COMMENTS_PULL_ROUTE => "pull",
        _ => return next.run(req).await,
    };

    let Ok(Path((owner, repo, id))) = path else {
        return next.run(req).await;
    };
    if !is_valid_owner(&owner) || !is_valid_repo(&repo) || id == 0 {
        return next.run(req).await;
    }

    let github_thread_url = format!("https://github.com/{owner}/{repo}/{category}/{id}");

    let response = next.run(req).await;
    let status = response.status();

    if !matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return response;
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'"),
    );
    if let Some(retry_after) = response.headers().get(RETRY_AFTER) {
        headers.insert(RETRY_AFTER, retry_after.clone());
    }

    let html = format!(
        "<!DOCTYPE html><html><body>\
         <p>Rate limit reached; try again later.</p>\
         <p>You can use <a href=\"{github_thread_url}\">GitHub</a></p>\
         </body></html>"
    );

    (status, headers, html).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_ratelimit_fallback() {
        let app = Router::new()
            .route(
                GH_COMMENTS_ROUTE,
                get(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(RETRY_AFTER, "5")],
                        "too fast",
                    )
                }),
            )
            .route(
                GH_COMMENTS_PULL_ROUTE,
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                GH_COMMENTS_ISSUES_ROUTE,
                get(|| async { (StatusCode::OK, "ok") }),
            )
            .route(
                "/gha-logs/{owner}/{repo}/{id}",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, "raw 429") }),
            )
            .route_layer(axum::middleware::from_fn(ratelimit_fallback));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/gh-comments/rust-lang/rust/67")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "5");
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(body.contains("https://github.com/rust-lang/rust/issues/67"));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/gh-comments/rust-lang/rust/issues/123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), "ok");

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/gh-comments/rust-lang/rust/pull/1040")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(body.contains("https://github.com/rust-lang/rust/pull/1040"));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/gha-logs/rust-lang/rust/999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), "raw 429");

        for uri in [
            "/gh-comments/rust_lang/rust/1",
            "/gh-comments/rust-lang/rust/0",
            "/gh-comments/rust-lang/rust/abc",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                std::str::from_utf8(&bytes).unwrap(),
                "too fast",
                "uri: {uri}"
            );
        }
    }
}
