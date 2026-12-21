//! Purpose: Allow any user to modify labels on GitHub issues and pull requests via comments.
//!
//! Labels are checked against the existing set in the git repository; the bot does not support
//! creating new labels.
//!
//! Parsing is done in the `parser::command::relabel` module.
//!
//! If the command was successful, there will be no feedback beyond the label change to reduce
//! notification noise.

use std::collections::BTreeSet;

use crate::errors::{UserError, user_error};
use crate::github::Label;
use crate::team_data::TeamClient;
use crate::{
    config::RelabelConfig,
    github::{self, Event},
    handlers::Context,
};
use anyhow::Context as _;
use parser::command::relabel::{LabelDelta, RelabelCommand};

use tracing as log;

pub(super) async fn handle_command(
    ctx: &Context,
    config: &RelabelConfig,
    event: &Event,
    input: RelabelCommand,
) -> anyhow::Result<()> {
    let Some(issue) = event.issue() else {
        return user_error!("Can only add and remove labels on issues and pull requests");
    };

    // If the input matches a valid alias, read the [relabel] config.
    // if any alias matches, extract the alias config (RelabelAliasConfig) and build a new RelabelCommand.
    let new_input = config.retrieve_command_from_alias(input);

    let is_member = is_member(&event.user(), &ctx.team).await;
    let mut unknown_labels: Vec<String> = Vec::new();
    let mut permission_error: Option<String> = None;

    // Check label authorization for the current user
    for delta in &new_input.0 {
        let name = delta.label() as &str;
        match check_filter(name, config, is_member) {
            Ok(CheckFilterResult::Allow) => {}
            Ok(CheckFilterResult::Deny) => {
                let label = &Label {
                    name: name.to_string(),
                };
                if !issue.contains_label(label)
                    && !issue.repository().has_label(&ctx.github, name).await?
                {
                    unknown_labels.push(name.to_string());
                } else {
                    permission_error.get_or_insert(format!(
                        "Label {name} can only be set by Rust team members"
                    ));
                }
            }
            Ok(CheckFilterResult::DenyUnknown) => {
                let label = &Label {
                    name: name.to_string(),
                };
                if !issue.contains_label(label)
                    && !issue.repository().has_label(&ctx.github, name).await?
                {
                    unknown_labels.push(name.to_string());
                } else {
                    permission_error.get_or_insert(format!(
                        "Label {name} can only be set by Rust team members;\
                 we were unable to check if you are a team member."
                    ));
                }
            }
            Err(err) => {
                permission_error.get_or_insert(err);
            }
        };
    }

    if !unknown_labels.is_empty() {
        return Err(UserError::UnknownLabels {
            labels: unknown_labels,
        }
        .into());
    }
    if let Some(err) = permission_error {
        return user_error!(err);
    }
    // Compute the labels to add and remove
    let (to_add, to_remove) = compute_label_deltas(&new_input.0);

    // Add labels
    issue
        .add_labels(&ctx.github, to_add.clone())
        .await
        .context("failed to add labels to the issue")?;

    // Remove labels
    issue
        .remove_labels(&ctx.github, to_remove.clone())
        .await
        .context("failed to remove labels from the issue")?;

    Ok(())
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum TeamMembership {
    Member,
    Outsider,
    Unknown,
}

async fn is_member(user: &github::GitHubUser, team: &TeamClient) -> TeamMembership {
    match team.is_team_member(&user.login).await {
        Ok(true) => TeamMembership::Member,
        Ok(false) => TeamMembership::Outsider,
        Err(err) => {
            log::error!("failed to check team membership: {err:?}");
            TeamMembership::Unknown
        }
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum CheckFilterResult {
    Allow,
    Deny,
    DenyUnknown,
}

/// Check if the team member is allowed to apply labels
/// configured in `allow_unauthenticated`
fn check_filter(
    label: &str,
    config: &RelabelConfig,
    is_member: TeamMembership,
) -> Result<CheckFilterResult, String> {
    if is_member == TeamMembership::Member {
        return Ok(CheckFilterResult::Allow);
    }
    let mut matched = false;
    for pattern in &config.allow_unauthenticated {
        match match_pattern(pattern, label) {
            Ok(MatchPatternResult::Allow) => matched = true,
            Ok(MatchPatternResult::Deny) => {
                // An explicit deny overrides any allowed pattern
                matched = false;
                break;
            }
            Ok(MatchPatternResult::NoMatch) => {}
            Err(err) => {
                log::error!("failed to match pattern {pattern}: {err}");
                return Err(format!("failed to match pattern {pattern}"));
            }
        }
    }
    if matched {
        Ok(CheckFilterResult::Allow)
    } else if is_member == TeamMembership::Outsider {
        Ok(CheckFilterResult::Deny)
    } else {
        Ok(CheckFilterResult::DenyUnknown)
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum MatchPatternResult {
    Allow,
    Deny,
    NoMatch,
}

fn match_pattern(pattern: &str, label: &str) -> anyhow::Result<MatchPatternResult> {
    let (pattern, inverse) = if let Some(pat) = pattern.strip_prefix('!') {
        (pat, true)
    } else {
        (pattern, false)
    };

    let glob = globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .build()?;

    Ok(match (glob.compile_matcher().is_match(label), inverse) {
        (true, false) => MatchPatternResult::Allow,
        (true, true) => MatchPatternResult::Deny,
        (false, _) => MatchPatternResult::NoMatch,
    })
}

fn compute_label_deltas(deltas: &[LabelDelta]) -> (Vec<Label>, Vec<Label>) {
    let mut add = BTreeSet::new();
    let mut remove = BTreeSet::new();

    for delta in deltas {
        match delta {
            LabelDelta::Add(label) => {
                let label = Label {
                    name: label.to_string(),
                };
                if !remove.remove(&label) {
                    add.insert(label);
                }
            }
            LabelDelta::Remove(label) => {
                let label = Label {
                    name: label.to_string(),
                };
                if !add.remove(&label) {
                    remove.insert(label);
                }
            }
        }
    }

    (add.into_iter().collect(), remove.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use parser::command::relabel::{Label, LabelDelta};
    use std::collections::HashMap;

    use super::{
        CheckFilterResult, MatchPatternResult, TeamMembership, check_filter, compute_label_deltas,
        match_pattern,
    };
    use crate::config::RelabelConfig;
    use crate::github::Label as GitHubLabel;
    use crate::tests::github::issue;

    #[test]
    fn test_match_pattern() -> anyhow::Result<()> {
        assert_eq!(
            match_pattern("I-*", "I-nominated")?,
            MatchPatternResult::Allow
        );
        assert_eq!(
            match_pattern("i-*", "I-nominated")?,
            MatchPatternResult::Allow
        );
        assert_eq!(
            match_pattern("!I-no*", "I-nominated")?,
            MatchPatternResult::Deny
        );
        assert_eq!(
            match_pattern("I-*", "T-infra")?,
            MatchPatternResult::NoMatch
        );
        assert_eq!(
            match_pattern("!I-no*", "T-infra")?,
            MatchPatternResult::NoMatch
        );
        Ok(())
    }

    #[test]
    fn test_check_filter() -> anyhow::Result<()> {
        macro_rules! t {
            ($($member:ident { $($label:expr => $res:ident,)* })*) => {
                let config = RelabelConfig {
                    allow_unauthenticated: vec!["T-*".into(), "I-*".into(), "!I-*nominated".into()],
                    aliases: HashMap::new()
                };
                $($(assert_eq!(
                    check_filter($label, &config, TeamMembership::$member),
                    Ok(CheckFilterResult::$res)
                );)*)*
            }
        }
        t! {
            Member {
                "T-release" => Allow,
                "I-slow" => Allow,
                "I-lang-nominated" => Allow,
                "I-nominated" => Allow,
                "A-spurious" => Allow,
            }
            Outsider {
                "T-release" => Allow,
                "I-slow" => Allow,
                "I-lang-nominated" => Deny,
                "I-nominated" => Deny,
                "A-spurious" => Deny,
            }
            Unknown {
                "T-release" => Allow,
                "I-slow" => Allow,
                "I-lang-nominated" => DenyUnknown,
                "I-nominated" => DenyUnknown,
                "A-spurious" => DenyUnknown,
            }
        }
        Ok(())
    }

    #[test]
    fn test_compute_label_deltas() {
        let mut deltas = vec![
            LabelDelta::Add(Label("I-nominated".to_string())),
            LabelDelta::Add(Label("I-nominated".to_string())),
            LabelDelta::Add(Label("I-lang-nominated".to_string())),
            LabelDelta::Add(Label("I-libs-nominated".to_string())),
            LabelDelta::Remove(Label("I-lang-nominated".to_string())),
        ];

        assert_eq!(
            compute_label_deltas(&deltas),
            (
                vec![
                    GitHubLabel {
                        name: "I-libs-nominated".to_string()
                    },
                    GitHubLabel {
                        name: "I-nominated".to_string()
                    },
                ],
                vec![],
            ),
        );

        deltas.push(LabelDelta::Remove(Label("needs-triage".to_string())));
        deltas.push(LabelDelta::Add(Label("I-lang-nominated".to_string())));

        assert_eq!(
            compute_label_deltas(&deltas),
            (
                vec![
                    GitHubLabel {
                        name: "I-lang-nominated".to_string()
                    },
                    GitHubLabel {
                        name: "I-libs-nominated".to_string()
                    },
                    GitHubLabel {
                        name: "I-nominated".to_string()
                    },
                ],
                vec![GitHubLabel {
                    name: "needs-triage".to_string()
                }],
            ),
        );
    }

    #[test]
    fn test_case_insensitive_label_lookup() {
        let issue = issue().labels(vec!["E-needs-mcve"]).call();

        assert!(issue.contains_label(&GitHubLabel {
            name: "E-needs-mcve".to_string(),
        }));
        assert!(issue.contains_label(&GitHubLabel {
            name: "e-needs-mcve".to_string(),
        }));
    }
}
