//! For pull requests that have changed the triagebot.toml, validate that the
//! changes are a valid configuration file.

use crate::{
    config::{CONFIG_FILE_NAME, Config, MentionsEntryConfig, MentionsEntryType},
    github::FileDiff,
    handlers::{Context, IssuesEvent, shortcut::ADDABLE_LABELS},
    utils::{ModifiedPathMatcher, PathMatcherError},
};
use anyhow::{Context as _, bail};
use std::collections::{BTreeMap, BTreeSet};
use tracing as log;

pub(super) async fn validate_config(
    ctx: &Context,
    event: &IssuesEvent,
    diff: &[FileDiff],
) -> anyhow::Result<Option<String>> {
    if !diff.iter().any(|diff| diff.filename == CONFIG_FILE_NAME) {
        return Ok(None);
    }

    let Some(pr_source) = &event.issue.head else {
        bail!("expected head commit");
    };
    let Some(repo) = &pr_source.repo else {
        bail!("repo is not available");
    };

    let triagebot_content = ctx
        .github
        .raw_file(&repo.full_name, &pr_source.sha, CONFIG_FILE_NAME)
        .await
        .context("{CONFIG_FILE_NAME} modified, but failed to get content")?;

    let triagebot_content = triagebot_content.unwrap_or_default();
    let triagebot_content = String::from_utf8_lossy(&triagebot_content);

    match toml::from_str::<crate::handlers::Config>(&triagebot_content) {
        Err(e) => {
            let position = match e.span() {
                // toml sometimes gives bad spans, see https://github.com/toml-rs/toml/issues/589
                Some(span) if span != (0..0) => {
                    let (line, col) = translate_position(&triagebot_content, span.start);
                    let url = format!(
                        "https://github.com/{}/blob/{}/{CONFIG_FILE_NAME}#L{line}",
                        repo.full_name, pr_source.sha
                    );
                    format!(" at position [{line}:{col}]({url})",)
                }
                Some(_) | None => String::new(),
            };

            Ok(Some(format!(
                "Invalid `triagebot.toml`{position}:\n\
                `````\n\
                {e}\n\
                `````",
            )))
        }
        Ok(config) => match validate_parsed_config(&config) {
            Ok(()) => Ok(validate_labels(ctx, event, &config).await),
            Err(err) => Ok(Some(err)),
        },
    }
}

fn configured_labels(config: &Config) -> BTreeMap<&str, BTreeSet<String>> {
    let ping = config.ping.iter().flat_map(|c| c.labels());
    let autolabel = config.autolabel.iter().flat_map(|c| c.labels());
    let relabel = config.relabel.iter().flat_map(|c| c.labels());
    let shortcut = config.shortcut.iter().flat_map(|_| {
        ADDABLE_LABELS
            .into_iter()
            .map(|label| ("[shortcut]".to_string(), label))
    });

    let mut labels: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (section, label) in ping.chain(autolabel).chain(relabel).chain(shortcut) {
        labels.entry(label).or_default().insert(section);
    }
    labels
}

async fn validate_labels(ctx: &Context, event: &IssuesEvent, config: &Config) -> Option<String> {
    let mut missing = Vec::new();

    for (label, sections) in configured_labels(config) {
        match event.issue.repository().has_label(&ctx.github, label).await {
            Ok(true) => {}
            Ok(false) => {
                let sections = Vec::from_iter(sections).join("`, `");
                missing.push(format!("- `{label}` (`{sections}`)"));
            }
            Err(err) => log::warn!("failed to check if label `{label}` exists: {err:?}"),
        }
    }

    if missing.is_empty() {
        return None;
    }

    let missing = missing.join("\n");
    Some(format!(
        "Invalid `triagebot.toml`:\n\
        Labels that don't exist in this repository:\n{missing}"
    ))
}

fn validate_parsed_config(config: &Config) -> Result<(), String> {
    if let Some(assign) = &config.assign {
        // Error if `[assign.owners]` is not empty (ie auto-assign) and the custom welcome message for assignee isn't set.
        if !assign.owners.is_empty()
            && let Some(custom_messages) = &assign.custom_messages
            && custom_messages.auto_assign_someone.is_none()
        {
            return Err("Invalid `triagebot.toml`:\n\
            `[assign.owners]` is populated but `[assign.custom_messages.auto-assign-someone]` is not set!"
                .to_string());
        }

        // Error if the LLM policy or contributing URLs are set but neither auto-assign or custom messages are set
        if assign.llm_policy_url.is_some() || assign.contributing_url.is_some() {
            if assign.owners.is_empty() && assign.custom_messages.is_none() {
                return Err("Invalid `triagebot.toml`:\n\
                    `[assign.llm_policy_url]` and/or `[assign.contributing_url]` are populated but neither `[assign.owners]` nor `[assign.custom_messages]` are populated."
                    .to_string());
            }
        }
    }

    // Validate patterns everywhere we allow glob matching
    let validate_path_pattern =
        |pat: &str, location: &str| match ModifiedPathMatcher::validate_entry(&pat) {
            Ok(()) => Ok(()),
            Err(PathMatcherError::Glob(err)) => {
                return Err(format!(
                    "Invalid `triagebot.toml`:\n\
                    {location} has an invalid glob syntax: {err}"
                ));
            }
            Err(PathMatcherError::NonRelativePath) => {
                return Err(format!(
                    "Invalid `triagebot.toml`:\n\
                    {location} has an invalid pattern: path must be \
                      relative (remove the `/` at the start)"
                ));
            }
        };

    // Validate patterns everywhere we allow glob matching
    let validate_glob_pattern = |pat: &str, location: &str| match globset::Glob::new(pat) {
        Ok(_glob) => Ok(()),
        Err(err) => {
            return Err(format!(
                "Invalid `triagebot.toml`:\n\
                    {location} has an invalid glob syntax: {err}"
            ));
        }
    };

    if let Some(mentions) = &config.mentions {
        for (entry, cfg @ MentionsEntryConfig { type_, .. }) in &mentions.entries {
            if type_ == &MentionsEntryType::Filename {
                validate_path_pattern(entry, &format!("`[mentions.\"{entry}\"]`"))?;
                if !cfg.trigger_files.is_empty() {
                    return Err(format!(
                        "Invalid `triagebot.toml`:\n\
                        `[mentions.\"{entry}\"]` has `trigger_files` \
                          which is only valid for `type = \"content\"`."
                    ));
                }
            }
            for file in &cfg.trigger_files {
                validate_path_pattern(
                    file,
                    &format!("`[mentions.\"{entry}\"] trigger_files \"{file}\"`"),
                )?;
            }
        }
    }

    if let Some(autolabel) = &config.autolabel {
        for (_label, cfg) in &autolabel.labels {
            for pat in &cfg.trigger_files {
                validate_path_pattern(pat, &format!("`autolabel.trigger_files` item `{pat}`"))?;
            }
        }
    }

    if let Some(autocomment) = &config.autocomment {
        for (_name, cfg) in &autocomment.configs {
            for pat in &cfg.trigger_labels {
                validate_glob_pattern(pat, &format!("`autocomment.trigger_labels` item `{pat}`"))?;
            }
            for pat in &cfg.exclude_labels {
                validate_glob_pattern(pat, &format!("`autocomment.exclude_labels` item `{pat}`"))?;
            }
        }
    }

    if let Some(rendered_link) = &config.rendered_link {
        for pat in &rendered_link.trigger_files {
            validate_path_pattern(pat, &format!("`rendered_link.trigger_files` item `{pat}`"))?;
        }

        for pat in &rendered_link.exclude_files {
            validate_path_pattern(pat, &format!("`rendered_link.exclude_files` item `{pat}`"))?;
        }
    }

    if let Some(large_pull_requests) = &config.large_pull_requests {
        for pat in &large_pull_requests.exclude_files {
            validate_path_pattern(
                pat,
                &format!("`large_pull_requests.exclude_files` item `{pat}`"),
            )?;
        }
    }

    Ok(())
}

/// Helper to translate a toml span to a `(line_no, col_no)` (1-based).
#[expect(
    clippy::sliced_string_as_bytes,
    reason = "don't know if the suggestion applies here, because of the char boundaries thing"
)]
fn translate_position(input: &str, index: usize) -> (usize, usize) {
    if input.is_empty() {
        return (0, index);
    }

    let safe_index = index.min(input.len() - 1);
    let column_offset = index - safe_index;

    let nl = input[0..safe_index]
        .as_bytes()
        .iter()
        .rev()
        .enumerate()
        .find(|(_, b)| **b == b'\n')
        .map(|(nl, _)| safe_index - nl - 1);
    let line_start = match nl {
        Some(nl) => nl + 1,
        None => 0,
    };
    let line = input[0..line_start]
        .as_bytes()
        .iter()
        .filter(|c| **c == b'\n')
        .count();
    let column = input[line_start..=safe_index].chars().count() - 1;
    let column = column + column_offset;

    (line + 1, column + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_labels_merges_sections() {
        let config = r#"
            [shortcut]

            [ping.a]
            message = "a"
            label = "S-blocked"
        "#;
        let config = toml::from_str::<Config>(config).unwrap();
        let labels = configured_labels(&config);
        assert_eq!(labels.len(), 3);
        assert!(!labels.contains_key("S-inactive"));
        assert_eq!(
            Vec::from_iter(&labels["S-blocked"]),
            ["[ping.a]", "[shortcut]"]
        );
    }
}
