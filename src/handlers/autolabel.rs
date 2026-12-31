use crate::{
    config::{AutolabelConfig, AutolabelLabelConfig},
    github::{IssuesAction, IssuesEvent, Label},
    handlers::Context,
    utils::ModifiedPathMatcher,
};
use anyhow::Context as _;
use tracing as log;

pub(super) struct AutolabelInput {
    add: Vec<Label>,
    remove: Vec<Label>,
}

pub(super) async fn parse_input(
    ctx: &Context,
    event: &IssuesEvent,
    config: Option<&AutolabelConfig>,
) -> Result<Option<AutolabelInput>, String> {
    let Some(config) = config else {
        return Ok(None);
    };

    // On opening a new PR or sync'ing the branch, look at the diff and try to
    // add any appropriate labels.
    //
    // FIXME: This will re-apply labels after a push that the user had tried to
    // remove. Not much can be done about that currently; the before/after on
    // synchronize may be straddling a rebase, which will break diff generation.
    let can_trigger_files = matches!(
        event.action,
        IssuesAction::Opened | IssuesAction::Synchronize
    );

    if can_trigger_files
        || matches!(
            event.action,
            IssuesAction::Closed
                | IssuesAction::Reopened
                | IssuesAction::ReadyForReview
                | IssuesAction::ConvertedToDraft
        )
        || event.has_base_changed()
    {
        let files = if can_trigger_files {
            event
                .issue
                .diff(&ctx.github)
                .await
                .map_err(|e| log::error!("failed to fetch diff: {e:?}"))
                .unwrap_or_default()
        } else {
            Default::default()
        };

        let mut autolabels = Vec::new();
        let mut to_remove = Vec::new();

        'outer: for (label, cfg) in &config.labels {
            let exclude_patterns =
                cfg.exclude_labels
                    .iter()
                    .filter_map(|label| match globset::Glob::new(label) {
                        Ok(exclude_glob) => Some(exclude_glob),
                        Err(error) => {
                            log::error!("invalid glob pattern: {error}");
                            None
                        }
                    });

            let exclude_patterns = match globset::GlobSet::new(exclude_patterns) {
                Ok(exclude_patterns) => exclude_patterns,
                Err(err) => {
                    log::error!("failed to create a glob set: {err:?}");
                    continue;
                }
            };

            for label in event.issue.labels() {
                if exclude_patterns.is_match(&label.name) {
                    // If we hit an excluded label, ignore this autolabel and check the next
                    continue 'outer;
                }
            }

            if event.issue.is_pr() {
                if let Some(files) = &files {
                    // This a PR with modified files.

                    // Add the matching labels for the modified files paths
                    let matcher = ModifiedPathMatcher::new(&cfg.trigger_files);
                    if files
                        .iter()
                        .any(|file_diff| matcher.is_match(&file_diff.filename))
                    {
                        autolabels.push(Label {
                            name: label.to_owned(),
                        });
                    }
                }

                let is_opened =
                    matches!(event.action, IssuesAction::Opened | IssuesAction::Reopened);
                let is_closed = matches!(event.action, IssuesAction::Closed);

                // Treat the following situations as a "new PR":
                // 1) PRs that were (re)opened and are not draft
                // 2) PRs that have been converted from a draft to being "ready for review"
                let is_opened_non_draft = is_opened && !event.issue.draft;
                let is_ready_for_review = event.action == IssuesAction::ReadyForReview;

                // Treat the following situations as a "new draft":
                // 1) PRs that were (re)opened and are draft
                // 2) PRs that have been converted to a draft
                let is_opened_as_draft = is_opened && event.issue.draft;
                let is_converted_to_draft = event.action == IssuesAction::ConvertedToDraft;

                // Treat the following situations as a "pr merged":
                // 1) PRs that were closed and have the merged status
                let is_closed_as_merged = is_closed && event.issue.merged_at.is_some();

                #[expect(clippy::if_same_then_else, reason = "suggested code looks ugly")]
                if cfg.new_pr && (is_opened_non_draft || is_ready_for_review) {
                    autolabels.push(Label {
                        name: label.to_owned(),
                    });
                } else if cfg.new_draft && (is_opened_as_draft || is_converted_to_draft) {
                    autolabels.push(Label {
                        name: label.to_owned(),
                    });
                } else if cfg.pr_merged && is_closed_as_merged {
                    autolabels.push(Label {
                        name: label.to_owned(),
                    });
                }

                // If a PR is converted to draft or closed, remove all the "new PR" labels.
                // Same for "new draft" labels when the PR is ready for review or closed.
                #[expect(clippy::if_same_then_else, reason = "suggested code looks ugly")]
                if cfg.new_pr
                    && matches!(
                        event.action,
                        IssuesAction::ConvertedToDraft | IssuesAction::Closed
                    )
                {
                    to_remove.push(Label {
                        name: label.to_owned(),
                    });
                } else if cfg.new_draft
                    && matches!(
                        event.action,
                        IssuesAction::ReadyForReview | IssuesAction::Closed
                    )
                {
                    to_remove.push(Label {
                        name: label.to_owned(),
                    });
                }
            } else {
                if cfg.new_issue && event.action == IssuesAction::Opened {
                    autolabels.push(Label {
                        name: label.to_owned(),
                    });
                }

                // If an issue is closed, remove all the "new issue" labels.
                if cfg.new_issue && event.action == IssuesAction::Closed {
                    to_remove.push(Label {
                        name: label.to_owned(),
                    });
                }
            }
        }

        if !autolabels.is_empty() || !to_remove.is_empty() {
            return Ok(Some(AutolabelInput {
                add: autolabels,
                remove: to_remove,
            }));
        }
    }

    if let IssuesAction::Labeled { label } = &event.action {
        let mut autolabels = Vec::new();
        let applied_label = &label.name;

        'outer: for (label, config) in labels_triggered_by(config, applied_label) {
            let exclude_patterns =
                config
                    .exclude_labels
                    .iter()
                    .filter_map(|label| match globset::Glob::new(label) {
                        Ok(exclude_glob) => Some(exclude_glob),
                        Err(error) => {
                            log::error!("invalid glob pattern: {error}");
                            None
                        }
                    });

            let exclude_patterns = match globset::GlobSet::new(exclude_patterns) {
                Ok(exclude_patterns) => exclude_patterns,
                Err(err) => {
                    log::error!("failed to create a glob set: {err:?}");
                    continue;
                }
            };

            for label in event.issue.labels() {
                if exclude_patterns.is_match(&label.name) {
                    // If we hit an excluded label, ignore this autolabel and check the next
                    continue 'outer;
                }
            }

            // If we reach here, no excluded labels were found, so we should apply the autolabel.
            autolabels.push(Label {
                name: label.to_owned(),
            });
        }
        if !autolabels.is_empty() {
            return Ok(Some(AutolabelInput {
                add: autolabels,
                remove: vec![],
            }));
        }
    }
    Ok(None)
}

/// Returns the autolabel rules that the newly applied label triggers.
///
/// Each entry in `trigger_labels` is a glob pattern, so `D-*` matches every
/// `D-` label. A plain label name only matches itself.
fn labels_triggered_by<'a>(
    config: &'a AutolabelConfig,
    applied_label: &str,
) -> Vec<(&'a str, &'a AutolabelLabelConfig)> {
    config
        .labels
        .iter()
        .filter(|(_, cfg)| {
            cfg.trigger_labels
                .iter()
                .any(|pattern| trigger_matches(pattern, applied_label))
        })
        .map(|(label, cfg)| (label.as_str(), cfg))
        .collect()
}

fn trigger_matches(pattern: &str, applied_label: &str) -> bool {
    match globset::Glob::new(pattern) {
        Ok(glob) => glob.compile_matcher().is_match(applied_label),
        Err(error) => {
            log::error!("invalid glob pattern in trigger_labels: {error}");
            // Keep the old exact-match behavior for a pattern that is not a valid glob.
            pattern == applied_label
        }
    }
}

pub(super) async fn handle_input(
    ctx: &Context,
    _config: &AutolabelConfig,
    event: &IssuesEvent,
    input: AutolabelInput,
) -> anyhow::Result<()> {
    event
        .issue
        .add_labels(&ctx.github, input.add)
        .await
        .context("failed to add the labels to the issue")?;

    event
        .issue
        .remove_labels(&ctx.github, input.remove)
        .await
        .context("failed to remove labels from the issue")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::labels_triggered_by;
    use crate::config::AutolabelConfig;

    fn config(toml: &str) -> AutolabelConfig {
        toml::from_str(toml).unwrap()
    }

    fn triggered(config: &AutolabelConfig, applied_label: &str) -> Vec<String> {
        let mut labels: Vec<String> = labels_triggered_by(config, applied_label)
            .into_iter()
            .map(|(label, _)| label.to_string())
            .collect();
        labels.sort();
        labels
    }

    #[test]
    fn exact_trigger_label() {
        let config = config(
            r#"
            [T-compiler]
            trigger_labels = ["A-diagnostics"]
            "#,
        );
        assert_eq!(triggered(&config, "A-diagnostics"), ["T-compiler"]);
        assert!(triggered(&config, "A-diagnostics-extra").is_empty());
        assert!(triggered(&config, "A-diag").is_empty());
    }

    #[test]
    fn glob_trigger_label() {
        let config = config(
            r#"
            [A-diagnostics]
            trigger_labels = ["D-*"]
            "#,
        );
        assert_eq!(triggered(&config, "D-confusing"), ["A-diagnostics"]);
        assert_eq!(
            triggered(&config, "D-newcomer-roadblock"),
            ["A-diagnostics"]
        );
        assert!(triggered(&config, "A-diagnostics").is_empty());
        assert!(triggered(&config, "d-confusing").is_empty());
    }

    #[test]
    fn several_rules_match() {
        let config = config(
            r#"
            [A-diagnostics]
            trigger_labels = ["D-*"]

            [T-compiler]
            trigger_labels = ["D-confusing", "A-lints"]

            [T-libs]
            trigger_labels = ["A-io"]
            "#,
        );
        assert_eq!(
            triggered(&config, "D-confusing"),
            ["A-diagnostics", "T-compiler"]
        );
        assert_eq!(triggered(&config, "A-lints"), ["T-compiler"]);
        assert!(triggered(&config, "A-docs").is_empty());
    }

    #[test]
    fn invalid_glob_falls_back_to_exact_match() {
        let config = config(
            r#"
            [needs-triage]
            trigger_labels = ["A-[broken"]
            "#,
        );
        assert_eq!(triggered(&config, "A-[broken"), ["needs-triage"]);
        assert!(triggered(&config, "A-b").is_empty());
    }

    #[test]
    fn no_trigger_labels() {
        let config = config(
            r#"
            [needs-relnotes-triage]
            pr_merged = true
            "#,
        );
        assert!(triggered(&config, "relnotes").is_empty());
    }
}
