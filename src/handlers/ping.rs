//! Purpose: Allow any user to ping a pre-selected group of people on GitHub via comments.
//!
//! The set of "teams" which can be pinged is intentionally restricted via configuration.
//!
//! Parsing is done in the `parser::command::ping` module.

use std::borrow::Cow;

use tracing as log;

use crate::{
    config::PingConfig,
    errors::user_error,
    github::{self, Event},
    handlers::Context,
    team_data::TeamClient,
    utils::join_with_and,
};
use parser::command::ping::PingCommand;

pub(super) async fn handle_command(
    ctx: &Context,
    config: &PingConfig,
    event: &Event,
    team_name: PingCommand,
) -> anyhow::Result<()> {
    let is_team_member = matches!(ctx.team.is_team_member(&event.user().login).await, Ok(true));

    if !is_team_member {
        let extra_teams = TeamClient::EXTRA_TEAMS_FOR_MEMBER_CHECK
            .iter()
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>();
        if let Some(extra_teams) = join_with_and(&extra_teams) {
            return user_error!(format!(
                "Only Rust team members (including {extra_teams}) can ping teams."
            ));
        }
        return user_error!("Only Rust team members can ping teams.");
    }

    let Some((gh_team, config)) = config.get_by_name(&team_name.team) else {
        return user_error!(format!(
            "This team (`{}`) cannot be pinged via this command; \
                    it may need to be added to `triagebot.toml` on the default branch.",
            team_name.team,
        ));
    };
    let Some(team) = ctx.team.get_team(gh_team).await? else {
        return user_error!(format!(
            "This team (`{}`) does not exist in the team repository.",
            team_name.team,
        ));
    };

    let mut label_note = None;
    if let Some(label) = &config.label
        && let Err(err) = event
            .issue()
            .unwrap()
            .add_labels(
                &ctx.github,
                vec![github::Label {
                    name: label.clone(),
                }],
            )
            .await
    {
        log::warn!("failed to add team label `{label}`: {err:?}");
        label_note = Some(format!(
            "*Psst, I couldn't add the `{label}` label, could someone add it for me?*"
        ));
    }

    let mut users = Vec::new();

    if let Some(gh) = team.github {
        let repo = event.issue().expect("has issue").repository();
        // Ping all github teams associated with this team repo team that are in this organization.
        // We cannot ping across organizations, but this should not matter, as teams should be
        // sync'd to the org for which triagebot is configured.
        for gh_team in gh.teams.iter().filter(|t| t.org == repo.organization) {
            users.push(format!("@{}/{}", gh_team.org, gh_team.name));
        }
    } else {
        for member in &team.members {
            users.push(format!("@{}", member.github));
        }
    }

    let ping_msg: Cow<_> = if users.is_empty() {
        "no known users to ping?".into()
    } else {
        format!("cc {}", users.join(" ")).into()
    };
    let mut comment = format!("{}\n\n{}", config.message, ping_msg);
    if let Some(note) = label_note {
        comment = format!("{comment}\n\n{note}");
    }
    event
        .issue()
        .expect("issue")
        .post_comment(&ctx.github, &comment)
        .await?;

    Ok(())
}
