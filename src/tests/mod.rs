use crate::crates_io::CratesIoApi;
use crate::db;
use crate::db::users::record_username;
use crate::db::{ClientPool, PooledClient, make_client};
use crate::github::GithubClient;
use crate::github::client::GithubAuth;
use crate::handlers::Context;
use crate::handlers::pr_tracking::{RepositoryWorkqueueMap, TrackedRepository};
use crate::team_data::TeamClient;
use crate::zulip::client::ZulipClient;
use octocrab::Octocrab;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_postgres::Config;
use tokio_postgres::config::Host;
use url::Url;

pub(crate) mod github;

/// Represents a connection to a Postgres database that can be
/// used in integration tests to test logic that interacts with
/// a database.
pub(crate) struct TestContext {
    ctx: Context,
    db_name: String,
    original_db_url: String,
    // Pre-cached client to avoid creating unnecessary connections in tests
    client: PooledClient,
}

impl TestContext {
    async fn new(db_url: &str) -> Self {
        let config: Config = db_url.parse().expect("Cannot parse connection string");

        // Create a new database that will be used for this specific test
        let client = make_client(&db_url)
            .await
            .expect("Cannot connect to database");
        let db_name = format!("db{}", uuid::Uuid::new_v4().to_string().replace("-", ""));
        client
            .execute(&format!("CREATE DATABASE {db_name}"), &[])
            .await
            .expect("Cannot create database");
        drop(client);

        // We need to connect to the database against, because Postgres doesn't allow
        // changing the active database mid-connection.
        // There does not seem to be a way to turn the config back into a connection
        // string, so construct it manually.
        let test_db_url = test_db_url(&config, &db_name);
        let pool = ClientPool::new(test_db_url.clone());
        let mut client = pool.get().await;
        db::run_migrations(&mut client)
            .await
            .expect("Cannot run database migrations");

        let octocrab = Octocrab::builder().build().unwrap();
        let github = GithubClient::new(
            GithubAuth::Pat {
                token: "gh-test-fake-token".into(),
            },
            Url::parse("https://api.github.com").unwrap(),
            Url::parse("https://api.github.com/graphql").unwrap(),
            Url::parse("https://raw.githubusercontent.com").unwrap(),
        );
        let zulip = ZulipClient::new(
            "https://rust-fake.zulipchat.com".to_string(),
            "test-bot@zulipchat.com".to_string(),
        );
        let team_api = TeamClient::new_from_env();
        let ctx = Context {
            github: github.clone(),
            github_aux: github,
            zulip,
            team: team_api,
            host_url: "https://triagebot.com".parse().unwrap(),
            crates_io: CratesIoApi::new(),
            db: pool,
            username: "triagebot-test".to_string(),
            octocrab,
            workqueue_map: RepositoryWorkqueueMap::new({
                let mut queues = HashMap::new();
                queues.insert(
                    TrackedRepository::new("rust-lang-test", "triagebot-test"),
                    Arc::new(RwLock::new(Default::default())),
                );
                queues
            }),
            gha_logs: Arc::new(RwLock::new(Default::default())),
            gh_comments: Arc::new(RwLock::new(Default::default())),
        };

        Self {
            db_name,
            original_db_url: db_url.to_string(),
            ctx,
            client,
        }
    }

    /// Returns a fake handler context.
    /// We currently do not mock outgoing nor incoming GitHub API calls,
    /// so the API endpoints will not be actually working.
    pub(crate) fn handler_ctx(&self) -> &Context {
        &self.ctx
    }

    pub(crate) fn db_client(&self) -> &PooledClient {
        &self.client
    }

    pub(crate) fn db_client_mut(&mut self) -> &mut PooledClient {
        &mut self.client
    }

    pub(crate) async fn add_user(&self, name: &str, id: u64) {
        record_username(self.db_client(), id, name)
            .await
            .expect("Cannot create user");
    }

    async fn finish(self) {
        // Cleanup the test database
        // First, we need to stop using the database
        drop(self.client);
        drop(self.ctx);

        // Then we need to connect to the default database and drop our test DB
        let client = make_client(&self.original_db_url)
            .await
            .expect("Cannot connect to database");
        client
            .execute(&format!("DROP DATABASE {}", self.db_name), &[])
            .await
            .unwrap();
    }
}

pub(crate) async fn run_db_test<F, Fut, Ctx>(f: F)
where
    F: FnOnce(TestContext) -> Fut,
    Fut: Future<Output = anyhow::Result<Ctx>>,
    Ctx: Into<TestContext>,
{
    if let Ok(db_url) = std::env::var("TEST_DB_URL") {
        let ctx = TestContext::new(&db_url).await;
        let ctx: TestContext = f(ctx).await.expect("Test failed").into();
        ctx.finish().await;
    } else {
        eprintln!("Skipping test because TEST_DB_URL was not passed");
    }
}

fn test_db_url(config: &Config, db_name: &str) -> String {
    let auth = match config.get_user() {
        Some(user) => match config.get_password() {
            Some(password) => format!(
                "{user}:{}@",
                std::str::from_utf8(password).expect("Postgres password is not valid UTF-8")
            ),
            None => format!("{user}@"),
        },
        None => String::new(),
    };
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(host)) => host.as_str(),
        #[cfg(unix)]
        Some(Host::Unix(_)) => {
            panic!("Unix sockets in Postgres connection string are not supported")
        }
        None => "localhost",
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    format!("postgresql://{auth}{host}:{port}/{db_name}")
}

#[test]
fn test_test_db_url_handles_missing_password_and_user() {
    let with_user: Config = "postgres://shambhuyadav@localhost:5432/triagebot_test"
        .parse()
        .unwrap();
    assert_eq!(
        test_db_url(&with_user, "db123"),
        "postgresql://shambhuyadav@localhost:5432/db123"
    );

    let without_user: Config = "postgres://localhost:5432/triagebot_test".parse().unwrap();
    assert_eq!(
        test_db_url(&without_user, "db123"),
        "postgresql://localhost:5432/db123"
    );

    let with_password: Config = "postgres://user:pass@localhost/triagebot_test"
        .parse()
        .unwrap();
    assert_eq!(
        test_db_url(&with_password, "db123"),
        "postgresql://user:pass@localhost:5432/db123"
    );
}
