//! This handler post one (or more) comments when a label is being added.
//!
//! It matches againts `trigger_labels` and `excludes_labels`.

use anyhow::Context as _;
use tracing as log;

use crate::{
    config::AutocommentConfig,
    github::{IssuesAction, IssuesEvent, Label},
    handlers::Context,
};

pub(super) struct AutocommentInput {
    comments: Vec<String>,
}

pub(super) async fn parse_input(
    _ctx: &Context,
    event: &IssuesEvent,
    config: Option<&AutocommentConfig>,
) -> Result<Option<AutocommentInput>, String> {
    let Some(config) = config else {
        return Ok(None);
    };

    if let IssuesAction::Labeled { label } = &event.action {
        let mut comments = Vec::new();

        for config in config.configs.values() {
            // Only continue if the added label matches any of the trigger patterns labels
            match any_label_matches(&config.trigger_labels, std::slice::from_ref(label)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    log::error!("failed to create a glob set: {err:?}");
                    continue;
                }
            }

            // Bail-out if the issue labels contains any exclusion patterns
            match any_label_matches(&config.exclude_labels, event.issue.labels()) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(err) => {
                    log::error!("failed to create a glob set: {err:?}");
                    continue;
                }
            }

            // If we reached here, a trigger label was found and no excluded labels
            // were found, so we should post the comment.
            comments.push(config.comment.clone());
        }

        if !comments.is_empty() {
            return Ok(Some(AutocommentInput { comments }));
        }
    }

    Ok(None)
}

pub(super) async fn handle_input(
    ctx: &Context,
    _config: &AutocommentConfig,
    event: &IssuesEvent,
    input: AutocommentInput,
) -> anyhow::Result<()> {
    // Join all the comments (separated by a Markdown line separator)
    let comment = input.comments.join("\n-------\n");

    event
        .issue
        .post_comment(&ctx.github, &comment)
        .await
        .context("failed to post the comment to the issue")?;

    Ok(())
}

/// Returns `true` if at least one label matches at least one of the glob patterns.
fn any_label_matches(patterns: &[String], labels: &[Label]) -> Result<bool, globset::Error> {
    let globs = patterns
        .iter()
        .filter_map(|pattern| match globset::Glob::new(pattern) {
            Ok(glob) => Some(glob),
            Err(error) => {
                log::error!("invalid glob pattern: {error}");
                None
            }
        });

    let glob_set = globset::GlobSet::new(globs)?;

    Ok(labels.iter().any(|label| glob_set.is_match(&label.name)))
}
