use crate::changelogs::ChangelogFormat;
use crate::github::{GithubClient, Repository};
use parser::command::relabel::{Label, LabelDelta, RelabelCommand};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::num::NonZeroU8;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};
use tracing as log;

pub(crate) static CONFIG_FILE_NAME: &str = "triagebot.toml";
const REFRESH_EVERY: Duration = Duration::from_secs(2 * 60); // Every two minutes

type MaybeConfig = Result<Arc<Config>, ConfigurationError>;

static CONFIG_CACHE: LazyLock<RwLock<HashMap<String, (MaybeConfig, Instant)>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

static ORG_CONFIGS: LazyLock<HashMap<&str, OrgConfig>> = LazyLock::new(|| {
    let mut configs = HashMap::new();
    configs.insert(
        "rust-lang",
        toml::from_str(include_str!("../rust-lang.triagebot.toml")).unwrap(),
    );
    configs
});

macro_rules! define_config {
    ($(
        $(#[$field_attr:meta])* $field:ident: $ty:ty
    ),* $(,)?) => {
        #[derive(PartialEq, Eq, Debug, serde::Deserialize)]
        #[serde(rename_all = "kebab-case")]
        #[serde(deny_unknown_fields)]
        pub(crate) struct Config {
            $(
                $(#[$field_attr])*
                pub(crate) $field: Option<$ty>,
            )*
        }

        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "kebab-case")]
        #[serde(deny_unknown_fields)]
        struct OrgConfig {
            $(
                $(#[$field_attr])*
                $field: Option<WithExcludedRepos<$ty>>,
            )*
        }

        macro_rules! merge_org_config {
            ($config:expr, $org_config:expr, $repo:expr) => {
                $(
                crate::config::merge_individual_config(&mut $config.$field, &$org_config.$field, $repo);
                )*
            };
        }
    };
}

// This struct maps each possible option of the triagebot.toml.
// See documentation of options at: https://forge.rust-lang.org/triagebot/pr-assignment.html#configuration
// When adding a new config option to the triagebot.toml, it must be also mapped here
// Will be used by the `issue_handlers!()` or `command_handlers!()` macros.
define_config! {
    relabel: RelabelConfig,
    assign: AssignConfig,
    ping: PingConfig,
    nominate: NominateConfig,
    prioritize: PrioritizeConfig,
    major_change: MajorChangeConfig,
    lock: LockConfig,
    close: CloseConfig,
    autolabel: AutolabelConfig,
    autocomment: AutocommentConfig,
    notify_zulip: NotifyZulipConfig,
    github_releases: GitHubReleasesConfig,
    review_submitted: ReviewSubmittedConfig,
    review_requested: ReviewRequestedConfig,
    undraft_comment: UndraftCommentConfig,
    shortcut: ShortcutConfig,
    note: NoteConfig,
    concern: ConcernConfig,
    mentions: MentionsConfig,
    no_merges: NoMergesConfig,
    pr_tracking: ReviewPrefsConfig,
    transfer: TransferConfig,
    merge: MergeConfig,
    merge_conflicts: MergeConflictConfig,
    bot_pull_requests: BotPullRequests,
    rendered_link: RenderedLinkConfig,
    large_pull_requests: LargePullRequests,
    #[serde(alias = "canonicalize-issue-links")]
    issue_links: IssueLinksConfig,
    behind_upstream: BehindUpstreamConfig,
    skipped_workflow_runs: SkippedWorkflowRunsConfig,
    backport: BackportConfig,
    range_diff: RangeDiffConfig,
    review_changes_since: ReviewChangesSinceConfig,
    view_all_comments_link: ViewAllCommentsLinkConfig,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NominateConfig {
    // team name -> label
    pub(crate) teams: HashMap<String, String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct PingConfig {
    // team name -> message
    // message will have the cc string appended
    #[serde(flatten)]
    teams: HashMap<String, PingTeamConfig>,
}

impl PingConfig {
    pub(crate) fn get_by_name(&self, team: &str) -> Option<(&str, &PingTeamConfig)> {
        if let Some((team, cfg)) = self.teams.get_key_value(team) {
            return Some((team, cfg));
        }

        for (name, cfg) in &self.teams {
            if cfg.alias.contains(team) {
                return Some((name, cfg));
            }
        }

        None
    }

    pub(crate) fn labels(&self) -> impl Iterator<Item = (String, &str)> {
        self.teams
            .iter()
            .filter_map(|(team, cfg)| Some((format!("[ping.{team}]"), cfg.label.as_deref()?)))
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PingTeamConfig {
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) alias: HashSet<String>,
    pub(crate) label: Option<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignReviewPrefsConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignCustomMessages {
    /// Message with reviewer automatically chosen (placeholder `{assignee}`).
    ///
    /// If the PR author is first time contributor [`auto_assign_someone_welcome`] is prefered (if set).
    #[serde(default)]
    pub(crate) auto_assign_someone: Option<String>,
    /// Message without a reviewer automatically chosen
    ///
    /// If the PR author is first time contributor [`auto_assign_no_one_welcome`] is prefered (if set).
    #[serde(default)]
    pub(crate) auto_assign_no_one: Option<String>,
    /// Welcome message with reviewer chosen (`{assignee}`), only used for first timer.
    ///
    /// If unset, fallback to [`auto_assign_someone`].
    #[serde(default)]
    pub(crate) auto_assign_someone_welcome: Option<String>,
    /// Welcome message without a reviewer chosen, only used for first timer.
    ///
    /// If unset, fallback to [`auto_assign_no_one`].
    #[serde(default)]
    pub(crate) auto_assign_no_one_welcome: Option<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignConfig {
    /// If enabled, then posts a warning comment if the PR is opened against a
    /// different branch than the default (usually master or main).
    #[serde(default)]
    pub(crate) warn_non_default_branch: WarnNonDefaultBranchConfig,
    /// A contributing URL to include in the welcome message.
    pub(crate) contributing_url: Option<String>,
    /// A URL to a LLM policy for this repository, to include in the welcome message.
    pub(crate) llm_policy_url: Option<String>,
    /// Community reviews before auto-assignement
    #[serde(default)]
    pub(crate) community_reviews: Option<AssignCommunityReviewsConfig>,
    /// Ad-hoc groups that can be referred to in `owners`.
    #[serde(default)]
    pub(crate) adhoc_groups: HashMap<String, Vec<String>>,
    /// Users to assign when a new PR is opened.
    /// The key is a gitignore-style path, and the value is a list of
    /// usernames, team names, or ad-hoc groups.
    #[serde(default)]
    pub(crate) owners: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) users_on_vacation: HashSet<String>,
    /// Should review preferences be taken into account when deciding who to assign to a PR?
    #[serde(default)]
    pub(crate) review_prefs: Option<AssignReviewPrefsConfig>,
    /// Custom welcome messages
    #[serde(default)]
    pub(crate) custom_messages: Option<AssignCustomMessages>,
}

impl AssignConfig {
    pub(crate) fn is_on_vacation(&self, user: &str) -> bool {
        let name_lower = user.to_lowercase();
        self.users_on_vacation
            .iter()
            .any(|vacationer| name_lower == vacationer.to_lowercase())
    }

    /// Return a "fallback" adhoc group, which is used for assigning reviewers if no other
    /// reviewer was found.
    pub(crate) fn fallback_review_group(&self) -> Option<&[String]> {
        self.adhoc_groups.get("fallback").map(Vec::as_slice)
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignCommunityReviewsConfig {
    /// The minimum number of community reviews before automatic assignment is performed
    pub(crate) minimum_approvals: NonZeroU8,
    /// Label indicating that community reviews are required
    pub(crate) label: String,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
pub(crate) enum WarnNonDefaultBranchConfig {
    Simple(bool),
    Extended {
        enable: bool,
        /// List of exceptions that have a different default branch
        #[serde(default)]
        exceptions: Vec<WarnNonDefaultBranchException>,
    },
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WarnNonDefaultBranchException {
    /// Substring in the title that match this exception
    pub(crate) title: String,
    /// The actual branch that should be associated with the issue
    pub(crate) branch: String,
}

impl Default for WarnNonDefaultBranchConfig {
    fn default() -> WarnNonDefaultBranchConfig {
        WarnNonDefaultBranchConfig::Simple(false)
    }
}

impl WarnNonDefaultBranchConfig {
    pub(crate) fn enabled_and_exceptions(&self) -> Option<&[WarnNonDefaultBranchException]> {
        match self {
            WarnNonDefaultBranchConfig::Simple(enable) => enable.then(|| &[] as &[_]),
            WarnNonDefaultBranchConfig::Extended { enable, exceptions } => {
                enable.then(|| exceptions.as_slice())
            }
        }
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoMergesConfig {
    /// No action will be taken on PRs with these substrings in the title.
    #[serde(default)]
    pub(crate) exclude_titles: Vec<String>,
    /// Set these labels on the PR when merge commits are detected.
    #[serde(default)]
    pub(crate) labels: Vec<String>,
    /// Override the default message to post when merge commits are detected.
    ///
    /// This message will always be followed up with
    /// "The following commits are merge commits:" and then
    /// a list of the merge commits.
    pub(crate) message: Option<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoteConfig {
    #[serde(default)]
    _empty: (),
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConcernConfig {
    /// Set the labels on the PR when concerns are active.
    #[serde(default)]
    pub(crate) labels: Vec<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct MentionsConfig {
    #[serde(flatten)]
    pub(crate) entries: HashMap<String, MentionsEntryConfig>,
}

#[derive(PartialEq, Eq, Debug, Default, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MentionsEntryType {
    #[default]
    Filename,
    Content,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MentionsEntryConfig {
    #[serde(alias = "type")]
    #[serde(default)]
    pub(crate) type_: MentionsEntryType,
    /// Additional path globs to filter; primarily useful for `type = "content"`
    #[serde(default)]
    pub(crate) trigger_files: Vec<String>,
    pub(crate) message: Option<String>,
    #[serde(default)]
    pub(crate) cc: Vec<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct RelabelConfig {
    #[serde(default)]
    pub(crate) allow_unauthenticated: Vec<String>,
    // alias identifier -> labels
    #[serde(flatten)]
    pub(crate) aliases: HashMap<String, RelabelAliasConfig>,
}

impl RelabelConfig {
    pub(crate) fn retrieve_command_from_alias(&self, input: RelabelCommand) -> RelabelCommand {
        let mut deltas = vec![];
        // parse all tokens: if one matches an alias, extract the labels
        // else, it will assumed to be a label
        for tk in input.0.into_iter() {
            let name = tk.label() as &str;
            if let Some(alias) = self.aliases.get(name) {
                let cmd = alias.to_command(matches!(tk, LabelDelta::Remove(_)));
                deltas.extend(cmd.0);
            } else {
                deltas.push(tk);
            }
        }
        RelabelCommand(deltas)
    }

    pub(crate) fn labels(&self) -> impl Iterator<Item = (String, &str)> {
        self.aliases.iter().flat_map(|(alias, cfg)| {
            cfg.add_labels
                .iter()
                .chain(&cfg.rem_labels)
                .map(move |label| (format!("[relabel.{alias}]"), label.as_str()))
        })
    }
}

#[derive(Default, PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct RelabelAliasConfig {
    /// Labels to be added
    pub(crate) add_labels: Vec<String>,
    /// Labels to be removed
    pub(crate) rem_labels: Vec<String>,
}

impl RelabelAliasConfig {
    /// Translate a RelabelAliasConfig into a RelabelCommand for GitHub consumption
    fn to_command(&self, inverted: bool) -> RelabelCommand {
        let mut deltas = Vec::new();
        let mut add_labels = &self.add_labels;
        let mut rem_labels = &self.rem_labels;

        // if the polarity of the alias is inverted, swap labels before parsing the command
        if inverted {
            std::mem::swap(&mut add_labels, &mut rem_labels);
        }

        for l in add_labels.iter() {
            deltas.push(LabelDelta::Add(Label(l.into())));
        }
        for l in rem_labels.iter() {
            deltas.push(LabelDelta::Remove(Label(l.into())));
        }
        RelabelCommand(deltas)
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShortcutConfig {
    #[serde(default)]
    _empty: (),
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrioritizeConfig {
    pub(crate) label: String,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct AutolabelConfig {
    #[serde(flatten)]
    pub(crate) labels: HashMap<String, AutolabelLabelConfig>,
}

impl AutolabelConfig {
    pub(crate) fn get_by_trigger(&self, trigger: &str) -> Vec<(&str, &AutolabelLabelConfig)> {
        let mut results = Vec::new();
        for (label, cfg) in &self.labels {
            if cfg.trigger_labels.iter().any(|l| l == trigger) {
                results.push((label.as_str(), cfg));
            }
        }
        results
    }

    pub(crate) fn labels(&self) -> impl Iterator<Item = (String, &str)> {
        self.labels.iter().flat_map(|(name, cfg)| {
            let triggers = cfg
                .trigger_labels
                .iter()
                .map(String::as_str)
                .filter(|label| !label.contains(['*', '?', '[']));
            std::iter::once(name.as_str())
                .chain(triggers)
                .map(move |label| (format!("[autolabel.\"{name}\"]"), label))
        })
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutolabelLabelConfig {
    #[serde(default)]
    pub(crate) trigger_labels: Vec<String>,
    #[serde(default)]
    pub(crate) exclude_labels: Vec<String>,
    #[serde(default)]
    pub(crate) trigger_files: Vec<String>,
    #[serde(default)]
    pub(crate) new_pr: bool,
    #[serde(default)]
    pub(crate) new_issue: bool,
    #[serde(default)]
    pub(crate) new_draft: bool,
    #[serde(default)]
    pub(crate) pr_merged: bool,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct AutocommentConfig {
    #[serde(flatten)]
    pub(crate) configs: HashMap<String, AutocommentConfigConfig>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutocommentConfigConfig {
    pub(crate) comment: String,
    pub(crate) trigger_labels: Vec<String>,
    #[serde(default)]
    pub(crate) exclude_labels: Vec<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct NotifyZulipConfig {
    #[serde(flatten)]
    pub(crate) labels: HashMap<String, NotifyZulipTablesConfig>,
}

#[derive(PartialEq, Eq, Debug, Clone)]
pub(crate) struct NotifyZulipTablesConfig {
    pub(crate) subtables: HashMap<String, NotifyZulipLabelConfig>,
}

impl<'de> serde::Deserialize<'de> for NotifyZulipTablesConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        use toml::Value;

        // Deserialize into a toml::value::Table for dynamic inspection
        let table = toml::Value::deserialize(deserializer)?
            .as_table()
            .cloned()
            .ok_or_else(|| Error::custom("expected a TOML table"))?;

        let mut subtables = HashMap::new();
        let mut direct_fields = toml::value::Table::new();

        for (k, v) in table {
            if let Some(subtable) = v.as_table() {
                // This is a subtable; deserialize as NotifyZulipLabelConfig
                let sub = NotifyZulipLabelConfig::deserialize(Value::Table(subtable.clone()))
                    .map_err(Error::custom)?;
                subtables.insert(k, sub);
            } else {
                // This is a direct field; collect for the "" entry
                direct_fields.insert(k, v);
            }
        }

        if !direct_fields.is_empty() {
            let direct = NotifyZulipLabelConfig::deserialize(Value::Table(direct_fields))
                .map_err(Error::custom)?;
            subtables.insert(String::new(), direct);
        }

        Ok(NotifyZulipTablesConfig { subtables })
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotifyZulipLabelConfig {
    pub(crate) zulip_stream: u64,
    pub(crate) topic: String,
    #[serde(default)]
    pub(crate) github_comment: Option<String>,
    #[serde(rename = "message_on_add", default, deserialize_with = "string_or_seq")]
    pub(crate) messages_on_add: Vec<String>,
    #[serde(
        rename = "message_on_remove",
        default,
        deserialize_with = "string_or_seq"
    )]
    pub(crate) messages_on_remove: Vec<String>,
    #[serde(
        rename = "message_on_close",
        default,
        deserialize_with = "string_or_seq"
    )]
    pub(crate) messages_on_close: Vec<String>,
    #[serde(
        rename = "message_on_close_success",
        default,
        deserialize_with = "string_or_seq"
    )]
    pub(crate) messages_on_close_success: Vec<String>,
    #[serde(
        rename = "message_on_reopen",
        default,
        deserialize_with = "string_or_seq"
    )]
    pub(crate) messages_on_reopen: Vec<String>,
    #[serde(default)]
    pub(crate) required_labels: Vec<String>,
    /// Labels which the issue should *NOT* have for this config to match
    #[serde(default)]
    pub(crate) excluded_labels: Vec<String>,
    /// Whether to edit the PR's body, linking to the Zulip stream. The link text itself is customizable.
    #[serde(default)]
    pub(crate) github_body_link_text: Option<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MajorChangeConfig {
    /// A username (typically a group, e.g. T-lang) to ping on Zulip for newly
    /// opened proposals.
    pub(crate) zulip_ping: String,
    /// This label allows an issue to participate in the major change process
    /// (i.e., creates a Zulip thread, tracks seconding, etc.)
    // This has a default primarily for backwards compatibility.
    #[serde(default = "MajorChangeConfig::enabling_label_default")]
    pub(crate) enabling_label: String,
    /// This is the label applied when issuing a `@rustbot second` command, it
    /// indicates that the proposal has moved into the 10 day waiting period.
    pub(crate) second_label: String,
    /// This is the label applied after the waiting period has successfully
    /// elapsed (currently not automatically applied; this must be done
    /// manually).
    // This has a default primarily for backwards compatibility.
    #[serde(default = "MajorChangeConfig::accept_label_default")]
    pub(crate) accept_label: String,
    /// This is the label to be added to newly opened proposals, so they can be
    /// discussed in a meeting.
    pub(crate) meeting_label: String,
    /// This label signals there are concern(s) about the proposal.
    pub(crate) concerns_label: Option<String>,
    /// Waiting period after second for the major change to become accepted.
    #[serde(default = "MajorChangeConfig::waiting_period_default")]
    pub(crate) waiting_period: u16,
    /// Enables automatic closing of the major change when the waiting period is completed.
    #[serde(default)]
    pub(crate) auto_closing: bool,
    /// The Zulip stream ID where the messages about the status of
    /// the major changed should be relayed.
    pub(crate) zulip_stream: u64,
    /// Extra text in the opening major change.
    pub(crate) open_extra_text: Option<String>,
    /// Template for a tracking issue to be created when the major change is accepted
    #[serde(rename = "tracking-issue-template")]
    pub(crate) tracking_issue_template: Option<MajorChangeTrackingIssueTemplateConfig>,
}

impl MajorChangeConfig {
    fn enabling_label_default() -> String {
        String::from("major-change")
    }
    fn accept_label_default() -> String {
        String::from("major-change-accepted")
    }
    fn waiting_period_default() -> u16 {
        10
    }
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct MajorChangeTrackingIssueTemplateConfig {
    /// Template for the title
    pub(crate) title: String,
    /// Repository where to create the tracking issue (otherwise the current repository)
    pub(crate) repository: Option<String>,
    /// List of labels to add to the issue
    pub(crate) labels: Vec<String>,
    /// Template of the body
    pub(crate) body: String,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LockConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewSubmittedConfig {
    pub(crate) review_labels: Vec<String>,
    pub(crate) reviewed_label: String,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewRequestedConfig {
    pub(crate) remove_labels: Vec<String>,
    pub(crate) add_labels: Vec<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UndraftCommentConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct GitHubReleasesConfig {
    pub(crate) format: ChangelogFormat,
    pub(crate) project_name: String,
    pub(crate) changelog_path: String,
    pub(crate) changelog_branch: String,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct ReviewPrefsConfig {
    #[serde(default)]
    _empty: (),
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeConfig {
    #[serde(rename = "type")]
    pub(crate) type_: MergeType,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MergeType {
    /// Github Merge queue
    MergeQueue,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeConflictConfig {
    #[serde(default)]
    pub remove: HashSet<String>,
    #[serde(default)]
    pub add: HashSet<String>,
    #[serde(default)]
    pub unless: HashSet<String>,
    /// Should we consider PRs from bots (like dependabot)
    #[serde(default)]
    pub(crate) consider_prs_from_bots: bool,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct BotPullRequests {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct LargePullRequests {
    /// Path globs to exclude; useful for only focusing on logic code,
    /// permitting as much testing as possible.
    #[serde(default)]
    pub(crate) exclude_files: Vec<String>,

    /// No action will be taken on PRs with these substrings in the title.
    /// Useful for ignoring subtree syncs.
    pub(crate) exclude_titles: Vec<String>,
    /// The amount of lines (either additions or deletions) that a pull request has to contain to trigger a warning
    pub(crate) threshold: u64,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct RenderedLinkConfig {
    /// List of paths to watch for modifications
    pub(crate) trigger_files: Vec<String>,
    /// List of paths to exclude from watching for modifications
    #[serde(default)]
    pub(crate) exclude_files: Vec<String>,
}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueLinksConfig {
    #[serde(default)]
    pub(crate) check_commits: IssueLinksCheckCommitsConfig,
}

#[derive(PartialEq, Eq, Debug, Clone, Default)]
pub(crate) enum IssueLinksCheckCommitsConfig {
    /// No checking of commits
    Off,
    /// Only check for uncanonicalized issue links in commits
    Uncanonicalized,
    /// Check for all issue links in commits
    #[default]
    All,
}

impl<'de> serde::Deserialize<'de> for IssueLinksCheckCommitsConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct CheckCommitsVisitor;

        impl serde::de::Visitor<'_> for CheckCommitsVisitor {
            type Value = IssueLinksCheckCommitsConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a bool or the string \"uncanonicalized\"")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(if v {
                    IssueLinksCheckCommitsConfig::All
                } else {
                    IssueLinksCheckCommitsConfig::Off
                })
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if v == "uncanonicalized" {
                    Ok(IssueLinksCheckCommitsConfig::Uncanonicalized)
                } else {
                    Err(E::custom("expected \"uncanonicalized\""))
                }
            }
        }

        deserializer.deserialize_any(CheckCommitsVisitor)
    }
}

/// Configuration for PR behind commits checks
#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct BehindUpstreamConfig {
    /// The threshold of days for parent commit age to trigger a warning.
    /// Default is 7 days if not specified.
    pub(crate) days_threshold: Option<usize>,
}

/// Configuration for PR skipped workflows runs commits checks
#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct SkippedWorkflowRunsConfig {}

#[derive(PartialEq, Eq, Debug, Clone, serde::Deserialize)]
pub(crate) struct BackportConfig {
    // Config identifier -> labels
    #[serde(flatten)]
    pub(crate) configs: HashMap<String, BackportRuleConfig>,
}

#[derive(Default, PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct BackportRuleConfig {
    /// Prerequisite label(s) (one of them) to trigger this handler for a specific team
    pub(crate) required_pr_labels: Vec<String>,
    /// Prerequisite label for an issue to qualify as regression
    pub(crate) required_issue_label: String,
    /// Labels to be added to a pull request closing the regression
    pub(crate) add_labels: Vec<String>,
}

/// Configuration for rebase range-diff comment
#[derive(Default, PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct RangeDiffConfig {
    /// Should we consider force-push from bots (like dependabot)
    #[serde(default)]
    pub(crate) consider_push_from_bots: bool,
}

/// Configuration for the changes since link on review body
#[derive(Default, PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewChangesSinceConfig {}

/// Configuration for "View all comments" link feature
#[derive(Default, PartialEq, Eq, Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewAllCommentsLinkConfig {
    /// Threshold at which to add the link
    #[serde(default)]
    pub(crate) threshold: Option<u32>,
    /// If issues should be prevented from having the link
    #[serde(default)]
    pub(crate) exclude_issues: bool,
    /// If PRs should be prevented from having the link
    #[serde(default)]
    pub(crate) exclude_prs: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
struct WithExcludedRepos<T> {
    #[serde(flatten)]
    config: T,
    #[serde(default)]
    excluded_repos: Vec<String>,
}

pub(crate) async fn get(gh: &GithubClient, repo: &Repository) -> MaybeConfig {
    if let Some(config) = get_cached_config(&repo.full_name) {
        log::trace!("returning config for {} from cache", repo.full_name);
        config
    } else {
        log::trace!("fetching fresh config for {}", repo.full_name);
        let res = get_fresh_config(gh, repo).await;
        CONFIG_CACHE
            .write()
            .unwrap()
            .insert(repo.full_name.to_string(), (res.clone(), Instant::now()));
        res
    }
}

fn get_cached_config(repo: &str) -> Option<MaybeConfig> {
    let cache = CONFIG_CACHE.read().unwrap();
    cache.get(repo).and_then(|(config, fetch_time)| {
        if fetch_time.elapsed() < REFRESH_EVERY {
            Some(config.clone())
        } else {
            None
        }
    })
}

fn merge_individual_config<T: Clone>(
    current_config: &mut Option<T>,
    org_config: &Option<WithExcludedRepos<T>>,
    repo: &Repository,
) {
    // We want to merge the organization config into the repo config
    // if the repo config is not set and the org config does not exclude
    // the current repository.
    if current_config.is_none()
        && let Some(from) = org_config
        && !from.excluded_repos.iter().any(|r| r == &repo.full_name)
    {
        *current_config = Some(from.config.clone());
    }
}

async fn get_fresh_config(gh: &GithubClient, repo: &Repository) -> MaybeConfig {
    let contents = gh
        .raw_file(&repo.full_name, &repo.default_branch, CONFIG_FILE_NAME)
        .await
        .map_err(|e| ConfigurationError::Http(Arc::new(e)))?
        .ok_or(ConfigurationError::Missing)?;

    let contents = String::from_utf8_lossy(&contents);
    let mut config = toml::from_str::<Config>(&contents).map_err(ConfigurationError::Toml)?;
    log::debug!("fresh configuration for {}: {:?}", repo.full_name, config);

    if let Some(org_config) = ORG_CONFIGS.get(repo.owner()) {
        merge_org_config!(&mut config, org_config, repo);
    }

    Ok(Arc::new(config))
}

#[derive(Clone, Debug)]
pub enum ConfigurationError {
    Missing,
    Toml(toml::de::Error),
    Http(Arc<anyhow::Error>),
}

impl std::error::Error for ConfigurationError {}

impl fmt::Display for ConfigurationError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ConfigurationError::Missing => write!(
                f,
                "This repository is not enabled to use triagebot.\n\
                 Add a `triagebot.toml` in the root of the default branch to enable it."
            ),
            ConfigurationError::Toml(e) => {
                write!(f, "Malformed `triagebot.toml` in default branch.\n{e}")
            }
            ConfigurationError::Http(e) => {
                write!(
                    f,
                    "Failed to query configuration for this repository.\n{e:?}"
                )
            }
        }
    }
}

fn string_or_seq<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("string or sequence of strings")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            Ok(vec![value.to_owned()])
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            serde::Deserialize::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
        }
    }

    deserializer.deserialize_any(Visitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_labels_skips_teams_without_one() {
        let config = r#"
            [ping.a]
            message = "a"
            label = "x"

            [ping.b]
            message = "b"
        "#;
        let config = toml::from_str::<Config>(config).unwrap();
        let labels: Vec<(String, &str)> = config.ping.as_ref().unwrap().labels().collect();
        assert_eq!(labels, [("[ping.a]".to_string(), "x")]);
    }

    #[test]
    fn autolabel_labels_skips_globs_and_exclusions() {
        let config = r#"
            [autolabel."A-foo"]
            trigger_labels = ["T-bar", "T-*", "A-?", "A-[ab]"]
            exclude_labels = ["C-baz"]
        "#;
        let config = toml::from_str::<Config>(config).unwrap();
        let labels: Vec<&str> = config
            .autolabel
            .as_ref()
            .unwrap()
            .labels()
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels, ["A-foo", "T-bar"]);
    }

    #[test]
    fn relabel_labels_skips_allow_unauthenticated() {
        let config = r#"
            [relabel]
            allow-unauthenticated = ["T-*", "!I-*nominated"]

            [relabel.alias]
            add-labels = ["x"]
            rem-labels = ["y"]
        "#;
        let config = toml::from_str::<Config>(config).unwrap();
        let labels: Vec<&str> = config
            .relabel
            .as_ref()
            .unwrap()
            .labels()
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels, ["x", "y"]);
    }

    #[test]
    fn sample() {
        let config = r##"
            [relabel]
            allow-unauthenticated = [
                "C-*"
            ]

            [assign]
            users_on_vacation = ["jyn514"]

            [note]

            [close]

            [lock]

            [concern]
            labels = ["has-concerns"]

            [ping.compiler]
            message = """\
            So many people!\
            """
            label = "T-compiler"

            [ping.wg-meta]
            message = """\
            Testing\
            """

            [nominate.teams]
            compiler = "T-compiler"
            release = "T-release"
            core = "T-core"
            infra = "T-infra"

            [mentions."src/"]
            cc = ["@someone"]

            [mentions."target/"]
            message = "This is a message."
            cc = ["@someone"]

            [mentions."#[rustc_attr]"]
            type = "content"
            message = "This is a message."
            cc = ["@someone"]

            [mentions."miri"]
            type = "content"
            trigger_files = ["library/1", "library/2"]
            message = "This is a message."
            cc = ["@someone"]

            [shortcut]

            [issue-links]

            [rendered-link]
            trigger-files = ["posts/"]

            [large-pull-requests]
            threshold = 250
            exclude-files = ["tests/ui/*"]
            exclude-titles = ["subtree sync"]

            [behind-upstream]
            days-threshold = 14
            
            [skipped-workflow-runs]

            [backport.teamRed]
            required-pr-labels = ["T-libs"]
            required-issue-label = "regression-from-stable-to-stable"
            add-labels = ["stable-nominated"]

            [range-diff]

            [review-changes-since]

            [merge]
            type = "merge-queue"

            [undraft-comment]
        "##;
        let config = toml::from_str::<Config>(&config).unwrap();
        let mut ping_teams = HashMap::new();
        ping_teams.insert(
            "compiler".to_owned(),
            PingTeamConfig {
                message: "So many people!".to_owned(),
                label: Some("T-compiler".to_owned()),
                alias: HashSet::new(),
            },
        );
        ping_teams.insert(
            "wg-meta".to_owned(),
            PingTeamConfig {
                message: "Testing".to_owned(),
                label: None,
                alias: HashSet::new(),
            },
        );
        let mut nominate_teams = HashMap::new();
        nominate_teams.insert("compiler".to_owned(), "T-compiler".to_owned());
        nominate_teams.insert("release".to_owned(), "T-release".to_owned());
        nominate_teams.insert("core".to_owned(), "T-core".to_owned());
        nominate_teams.insert("infra".to_owned(), "T-infra".to_owned());

        let mut backport_configs = HashMap::new();
        backport_configs.insert(
            "teamRed".into(),
            BackportRuleConfig {
                required_pr_labels: vec!["T-libs".into()],
                required_issue_label: "regression-from-stable-to-stable".into(),
                add_labels: vec!["stable-nominated".into()],
            },
        );
        let backport_team_config = BackportConfig {
            configs: backport_configs,
        };

        assert_eq!(
            config,
            Config {
                relabel: Some(RelabelConfig {
                    allow_unauthenticated: vec!["C-*".into()],
                    aliases: HashMap::new()
                }),
                assign: Some(AssignConfig {
                    warn_non_default_branch: WarnNonDefaultBranchConfig::Simple(false),
                    contributing_url: None,
                    llm_policy_url: None,
                    adhoc_groups: HashMap::new(),
                    owners: HashMap::new(),
                    users_on_vacation: HashSet::from(["jyn514".into()]),
                    review_prefs: None,
                    custom_messages: None,
                    community_reviews: None,
                }),
                note: Some(NoteConfig { _empty: () }),
                ping: Some(PingConfig { teams: ping_teams }),
                nominate: Some(NominateConfig {
                    teams: nominate_teams
                }),
                shortcut: Some(ShortcutConfig { _empty: () }),
                prioritize: None,
                major_change: None,
                lock: Some(LockConfig {}),
                close: Some(CloseConfig {}),
                autolabel: None,
                autocomment: None,
                notify_zulip: None,
                github_releases: None,
                review_submitted: None,
                review_requested: None,
                mentions: Some(MentionsConfig {
                    entries: HashMap::from([
                        (
                            "src/".to_string(),
                            MentionsEntryConfig {
                                type_: MentionsEntryType::Filename,
                                trigger_files: vec![],
                                message: None,
                                cc: vec!["@someone".to_string()]
                            }
                        ),
                        (
                            "target/".to_string(),
                            MentionsEntryConfig {
                                type_: MentionsEntryType::Filename,
                                trigger_files: vec![],
                                message: Some("This is a message.".to_string()),
                                cc: vec!["@someone".to_string()]
                            }
                        ),
                        (
                            "#[rustc_attr]".to_string(),
                            MentionsEntryConfig {
                                type_: MentionsEntryType::Content,
                                trigger_files: vec![],
                                message: Some("This is a message.".to_string()),
                                cc: vec!["@someone".to_string()]
                            }
                        ),
                        (
                            "miri".to_string(),
                            MentionsEntryConfig {
                                type_: MentionsEntryType::Content,
                                trigger_files: vec![
                                    "library/1".to_string(),
                                    "library/2".to_string()
                                ],
                                message: Some("This is a message.".to_string()),
                                cc: vec!["@someone".to_string()]
                            }
                        ),
                    ])
                }),
                no_merges: None,
                pr_tracking: None,
                transfer: None,
                merge_conflicts: None,
                bot_pull_requests: None,
                rendered_link: Some(RenderedLinkConfig {
                    trigger_files: vec!["posts/".to_string()],
                    exclude_files: vec![],
                }),
                large_pull_requests: Some(LargePullRequests {
                    exclude_files: vec!["tests/ui/*".into()],
                    exclude_titles: vec!["subtree sync".into()],
                    threshold: 250,
                }),
                issue_links: Some(IssueLinksConfig {
                    check_commits: IssueLinksCheckCommitsConfig::All,
                }),
                behind_upstream: Some(BehindUpstreamConfig {
                    days_threshold: Some(14),
                }),
                skipped_workflow_runs: Some(SkippedWorkflowRunsConfig {}),
                concern: Some(ConcernConfig {
                    labels: vec!["has-concerns".to_string()],
                }),
                backport: Some(backport_team_config),
                range_diff: Some(RangeDiffConfig {
                    consider_push_from_bots: false
                }),
                review_changes_since: Some(ReviewChangesSinceConfig {}),
                view_all_comments_link: None,
                merge: Some(MergeConfig {
                    type_: MergeType::MergeQueue
                }),
                undraft_comment: Some(UndraftCommentConfig {}),
            }
        );
    }

    #[test]
    fn warn_non_default_branch_and_issue_links() {
        let config = r#"
            [assign]
            warn_non_default_branch.enable = true

            [assign.custom_messages]
            auto-assign-someone = "Welcome message, assigning {assignee}!"
            auto-assign-no-one = "Welcome message for when no reviewer could be found!"
            auto-assign-no-one-welcome = "test"

            [[assign.warn_non_default_branch.exceptions]]
            title = "[beta"
            branch = "beta"

            [[assign.warn_non_default_branch.exceptions]]
            title = "[stable"
            branch = "stable"

            [issue-links]
            check-commits = false

            [behind-upstream]
            days-threshold = 7
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config,
            Config {
                relabel: None,
                assign: Some(AssignConfig {
                    warn_non_default_branch: WarnNonDefaultBranchConfig::Extended {
                        enable: true,
                        exceptions: vec![
                            WarnNonDefaultBranchException {
                                title: "[beta".to_string(),
                                branch: "beta".to_string()
                            },
                            WarnNonDefaultBranchException {
                                title: "[stable".to_string(),
                                branch: "stable".to_string()
                            },
                        ],
                    },
                    custom_messages: Some(AssignCustomMessages {
                        auto_assign_someone: Some(
                            "Welcome message, assigning {assignee}!".to_string()
                        ),
                        auto_assign_no_one: Some(
                            "Welcome message for when no reviewer could be found!".to_string()
                        ),
                        auto_assign_someone_welcome: None,
                        auto_assign_no_one_welcome: Some("test".to_string()),
                    }),
                    contributing_url: None,
                    llm_policy_url: None,
                    adhoc_groups: HashMap::new(),
                    owners: HashMap::new(),
                    users_on_vacation: HashSet::new(),
                    review_prefs: None,
                    community_reviews: None,
                }),
                note: None,
                ping: None,
                concern: None,
                nominate: None,
                shortcut: None,
                prioritize: None,
                major_change: None,
                lock: None,
                close: None,
                autolabel: None,
                autocomment: None,
                notify_zulip: None,
                github_releases: None,
                review_submitted: None,
                review_requested: None,
                mentions: None,
                no_merges: None,
                pr_tracking: None,
                transfer: None,
                merge_conflicts: None,
                bot_pull_requests: None,
                rendered_link: None,
                large_pull_requests: None,
                issue_links: Some(IssueLinksConfig {
                    check_commits: IssueLinksCheckCommitsConfig::Off,
                }),
                behind_upstream: Some(BehindUpstreamConfig {
                    days_threshold: Some(7),
                }),
                skipped_workflow_runs: None,
                backport: None,
                range_diff: None,
                review_changes_since: None,
                view_all_comments_link: None,
                merge: None,
                undraft_comment: None,
            }
        );
    }

    #[test]
    fn assign_review_prefs() {
        let config = r#"
            [assign.review_prefs]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert!(matches!(
            config.assign.and_then(|c| c.review_prefs),
            Some(AssignReviewPrefsConfig {})
        ));
    }

    #[test]
    fn assign_review_min_reviews() {
        let config = r#"
            [assign.community_reviews]
            minimum_approvals = 2
            label = "S-waiting-on-community-reviews"
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.assign.and_then(|c| c.community_reviews),
            Some(AssignCommunityReviewsConfig {
                minimum_approvals: NonZeroU8::new(2).unwrap(),
                label: "S-waiting-on-community-reviews".to_string(),
            })
        );
    }

    #[test]
    fn relabel_alias_config() {
        let config = r#"
            [relabel.to-stable]
            add-labels = ["regression-from-stable-to-stable"]
            rem-labels = ["regression-from-stable-to-beta", "regression-from-stable-to-nightly"]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();

        let mut relabel_configs = HashMap::new();
        relabel_configs.insert(
            "to-stable".into(),
            RelabelAliasConfig {
                add_labels: vec!["regression-from-stable-to-stable".to_string()],
                rem_labels: vec![
                    "regression-from-stable-to-beta".to_string(),
                    "regression-from-stable-to-nightly".to_string(),
                ],
            },
        );

        let expected_cfg = RelabelConfig {
            allow_unauthenticated: vec![],
            aliases: relabel_configs,
        };

        assert_eq!(config.relabel, Some(expected_cfg));
    }

    #[test]
    fn relabel_alias() {
        // [relabel.my-alias]
        // add-labels = ["Alpha"]
        // rem-labels = ["Bravo", "Charlie"]
        let relabel_cfg = RelabelConfig {
            allow_unauthenticated: vec![],
            aliases: HashMap::from([(
                "my-alias".to_string(),
                RelabelAliasConfig {
                    add_labels: vec!["Alpha".to_string()],
                    rem_labels: vec!["Bravo".to_string(), "Charlie".to_string()],
                },
            )]),
        };

        // @triagebot label my-alias
        let deltas = vec![LabelDelta::Add(Label("my-alias".into()))];
        let new_input = relabel_cfg.retrieve_command_from_alias(RelabelCommand(deltas));
        assert_eq!(
            new_input,
            RelabelCommand(vec![
                LabelDelta::Add(Label("Alpha".into())),
                LabelDelta::Remove(Label("Bravo".into())),
                LabelDelta::Remove(Label("Charlie".into())),
            ])
        );

        // @triagebot label -my-alias
        let deltas = vec![LabelDelta::Remove(Label("my-alias".into()))];
        let new_input = relabel_cfg.retrieve_command_from_alias(RelabelCommand(deltas));
        assert_eq!(
            new_input,
            RelabelCommand(vec![
                LabelDelta::Add(Label("Bravo".into())),
                LabelDelta::Add(Label("Charlie".into())),
                LabelDelta::Remove(Label("Alpha".into())),
            ])
        );
    }

    #[test]
    fn relabel_alias_empty_config() {
        // empty alias config
        let relabel_cfg = RelabelConfig {
            allow_unauthenticated: vec![],
            aliases: HashMap::new(),
        };

        // @triagebot label T-compiler
        let deltas = vec![LabelDelta::Add(Label("T-compiler".into()))];
        let new_input = relabel_cfg.retrieve_command_from_alias(RelabelCommand(deltas));
        assert_eq!(
            new_input,
            RelabelCommand(vec![LabelDelta::Add(Label("T-compiler".into())),])
        );
    }

    #[test]
    fn issue_links_uncanonicalized() {
        let config = r#"
            [issue-links]
            check-commits = "uncanonicalized"
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert!(matches!(
            config.issue_links,
            Some(IssueLinksConfig {
                check_commits: IssueLinksCheckCommitsConfig::Uncanonicalized
            })
        ));
    }

    #[test]
    fn major_change() {
        let config = r#"
            [major-change]
            enabling_label = "major-change"
            meeting_label = "to-announce"
            second_label = "final-comment-period"
            concerns_label = "has-concerns"
            accept_label = "major-change-accepted"
            waiting_period = 1
            auto_closing = true
            zulip_stream = 224082
            zulip_ping = "Urgau"

            [major-change.tracking-issue-template]
            repository = "triagebot"
            title = "Tracking issue for MCP#${mcp_number}"
            body = """
Multi text body with ${mcp_issue} and ${mcp_title}
"""
            labels = ["C-tracking-issue", "T-compiler"]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.major_change,
            Some(MajorChangeConfig {
                zulip_ping: "Urgau".to_string(),
                enabling_label: "major-change".to_string(),
                second_label: "final-comment-period".to_string(),
                accept_label: "major-change-accepted".to_string(),
                meeting_label: "to-announce".to_string(),
                concerns_label: Some("has-concerns".to_string()),
                waiting_period: 1,
                auto_closing: true,
                zulip_stream: 224082,
                open_extra_text: None,
                tracking_issue_template: Some(MajorChangeTrackingIssueTemplateConfig {
                    title: "Tracking issue for MCP#${mcp_number}".to_string(),
                    repository: Some("triagebot".to_string()),
                    body: "Multi text body with ${mcp_issue} and ${mcp_title}\n".to_string(),
                    labels: vec!["C-tracking-issue".to_string(), "T-compiler".to_string()],
                })
            })
        );
    }

    #[test]
    fn relabel_new_config() {
        let config = r#"
            [relabel]
            allow-unauthenticated = ["ABCD-*"]

            [relabel.to-stable]
            add-labels = ["regression-from-stable-to-stable"]
            rem-labels = ["regression-from-stable-to-beta", "regression-from-stable-to-nightly"]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();

        let mut relabel_configs = HashMap::new();
        relabel_configs.insert(
            "to-stable".into(),
            RelabelAliasConfig {
                add_labels: vec!["regression-from-stable-to-stable".to_string()],
                rem_labels: vec![
                    "regression-from-stable-to-beta".to_string(),
                    "regression-from-stable-to-nightly".to_string(),
                ],
            },
        );

        let expected_cfg = RelabelConfig {
            allow_unauthenticated: vec!["ABCD-*".to_string()],
            aliases: relabel_configs,
        };

        assert_eq!(config.relabel, Some(expected_cfg));
    }

    #[test]
    fn autolabel() {
        let config = r#"
            [autolabel."needs-relnotes-triage"]
            pr_merged = true
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.autolabel,
            Some(AutolabelConfig {
                labels: {
                    let mut hm = HashMap::new();
                    hm.insert(
                        "needs-relnotes-triage".to_string(),
                        AutolabelLabelConfig {
                            trigger_labels: vec![],
                            exclude_labels: vec![],
                            trigger_files: vec![],
                            new_pr: false,
                            new_issue: false,
                            new_draft: false,
                            pr_merged: true,
                        },
                    );
                    hm
                }
            })
        );
    }

    #[test]
    fn autocomment() {
        let config = r#"
            [autocomment.foo-config]
            comment = """
This is a comment.
"""
            trigger_labels = ["foo"]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.autocomment,
            Some(AutocommentConfig {
                configs: {
                    let mut hm = HashMap::new();
                    hm.insert(
                        "foo-config".to_string(),
                        AutocommentConfigConfig {
                            comment: "This is a comment.\n".to_string(),
                            trigger_labels: vec!["foo".to_string()],
                            exclude_labels: vec![],
                        },
                    );
                    hm
                }
            })
        );
    }

    #[test]
    fn view_all_comments() {
        let config = r#"
            [view-all-comments-link]
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: None,
                exclude_issues: false,
                exclude_prs: false,
            })
        );
    }

    #[test]
    fn range_diff() {
        let config = r#"
            [range-diff]
            consider-push-from-bots = true
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.range_diff,
            Some(RangeDiffConfig {
                consider_push_from_bots: true
            }),
        );
    }

    #[test]
    fn view_all_comments_custom() {
        let config = r#"
            [view-all-comments-link]
            threshold = 25
            exclude-prs = true
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(25),
                exclude_issues: false,
                exclude_prs: true,
            })
        );
    }

    #[test]
    fn static_org_configs_validation() {
        let _configs = &*super::ORG_CONFIGS;
    }

    #[test]
    fn merge_org_config_repo_only() {
        let config = r#"
            [view-all-comments-link]
            threshold = 25
            exclude-prs = true
        "#;
        let mut config = toml::from_str::<Config>(&config).unwrap();

        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(25),
                exclude_issues: false,
                exclude_prs: true,
            })
        );

        let org_config = "";
        let org_config = toml::from_str::<OrgConfig>(&org_config).unwrap();

        assert_eq!(org_config.view_all_comments_link, None);

        let repo = Repository {
            full_name: "rust-lang/foo".to_string(),
            ..Default::default()
        };

        merge_org_config!(&mut config, org_config, &repo);

        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(25),
                exclude_issues: false,
                exclude_prs: true,
            })
        );
    }

    #[test]
    fn merge_org_config_no_override() {
        let config = r#"
            [view-all-comments-link]
            threshold = 999
        "#;
        let mut config = toml::from_str::<Config>(&config).unwrap();

        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(999),
                exclude_issues: false,
                exclude_prs: false,
            })
        );

        let org_config = r#"
            [view-all-comments-link]
            exclude-prs = true
        "#;
        let org_config = toml::from_str::<OrgConfig>(&org_config).unwrap();

        assert_eq!(
            org_config.view_all_comments_link,
            Some(WithExcludedRepos {
                config: ViewAllCommentsLinkConfig {
                    threshold: None,
                    exclude_issues: false,
                    exclude_prs: true,
                },
                excluded_repos: Vec::new(),
            })
        );

        let repo = Repository {
            full_name: "rust-lang/foo".to_string(),
            ..Default::default()
        };

        merge_org_config!(&mut config, org_config, &repo);

        // Config stays the same os the repo config
        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(999),
                exclude_issues: false,
                exclude_prs: false,
            })
        );
    }

    #[test]
    fn merge_org_config_append_org() {
        let config = "";
        let mut config = toml::from_str::<Config>(&config).unwrap();

        assert_eq!(config.view_all_comments_link, None);

        let org_config = r#"
            [view-all-comments-link]
            threshold = 25
            exclude-prs = true
        "#;
        let org_config = toml::from_str::<OrgConfig>(&org_config).unwrap();

        assert_eq!(
            org_config.view_all_comments_link,
            Some(WithExcludedRepos {
                config: ViewAllCommentsLinkConfig {
                    threshold: Some(25),
                    exclude_issues: false,
                    exclude_prs: true,
                },
                excluded_repos: Vec::new(),
            })
        );

        let repo = Repository {
            full_name: "rust-lang/foo".to_string(),
            ..Default::default()
        };

        merge_org_config!(&mut config, org_config, &repo);

        // Merged from a
        assert_eq!(
            config.view_all_comments_link,
            Some(ViewAllCommentsLinkConfig {
                threshold: Some(25),
                exclude_issues: false,
                exclude_prs: true,
            })
        );
    }

    #[test]
    fn merge_org_config_excluded_org() {
        let config = "";
        let mut config = toml::from_str::<Config>(&config).unwrap();

        assert_eq!(config.view_all_comments_link, None);

        let org_config = r#"
            [view-all-comments-link]
            threshold = 25
            exclude-prs = true
            excluded-repos = ["rust-lang/foo"]
        "#;
        let org_config = toml::from_str::<OrgConfig>(&org_config).unwrap();

        assert_eq!(
            org_config.view_all_comments_link,
            Some(WithExcludedRepos {
                config: ViewAllCommentsLinkConfig {
                    threshold: Some(25),
                    exclude_issues: false,
                    exclude_prs: true,
                },
                excluded_repos: vec!["rust-lang/foo".to_string()],
            })
        );

        let repo = Repository {
            full_name: "rust-lang/foo".to_string(),
            ..Default::default()
        };

        merge_org_config!(&mut config, org_config, &repo);

        // Stay empty as it's in an excluded repo
        assert_eq!(config.view_all_comments_link, None);
    }

    #[test]
    fn notify_zulip_minimum() {
        let config = r#"
            [notify-zulip."label-to-react-on"]
            zulip_stream = 0
            topic = "topic name"
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        let notify_zulip = config.notify_zulip.unwrap();
        let label_to_react_on = &notify_zulip.labels["label-to-react-on"];
        let subconfig = &label_to_react_on.subtables[""];
        assert_eq!(
            subconfig,
            &NotifyZulipLabelConfig {
                zulip_stream: 0,
                topic: "topic name".to_string(),
                github_comment: None,
                messages_on_add: vec![],
                messages_on_remove: vec![],
                messages_on_close: vec![],
                messages_on_close_success: vec![],
                messages_on_reopen: vec![],
                required_labels: vec![],
                excluded_labels: vec![],
                github_body_link_text: None,
            }
        );
    }

    #[test]
    fn notify_zulip_maximum() {
        let config = r#"
            [notify-zulip."label-to-react-on".clippy]
            zulip_stream = 0
            topic = "topic name"
            github_comment = "github comment"
            message_on_add = [
                "message one",
                "message two",
            ]
            message_on_remove = "on remove"
            message_on_close = "on close"
            message_on_close_success = "on close success"
            message_on_reopen = "on reopen"
            required_labels = ["required-label"]
            excluded_labels = ["excluded-label"]
            github_body_link_text = "See the Zulip notification!"
        "#;
        let config = toml::from_str::<Config>(&config).unwrap();
        let notify_zulip = config.notify_zulip.unwrap();
        let label_to_react_on = &notify_zulip.labels["label-to-react-on"];
        let subconfig = &label_to_react_on.subtables["clippy"];
        assert_eq!(
            subconfig,
            &NotifyZulipLabelConfig {
                zulip_stream: 0,
                topic: "topic name".to_string(),
                github_comment: Some("github comment".to_string()),
                messages_on_add: vec!["message one".to_string(), "message two".to_string()],
                messages_on_remove: vec!["on remove".to_string()],
                messages_on_close: vec!["on close".to_string()],
                messages_on_close_success: vec!["on close success".to_string()],
                messages_on_reopen: vec!["on reopen".to_string()],
                required_labels: vec!["required-label".to_string()],
                excluded_labels: vec!["excluded-label".to_string()],
                github_body_link_text: Some("See the Zulip notification!".to_string()),
            }
        );
    }
}
