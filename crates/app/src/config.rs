use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use ship_core::Mode;
use ship_integrations::{
    github::{App, AppConfig},
    model::{Provider, ProviderConfig},
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    #[serde(default = "database")]
    pub database_url_env: String,
    #[serde(default = "dashboard_token")]
    pub dashboard_token_env: String,
    #[serde(default = "webhook_secret")]
    pub webhook_secret_env: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "workers")]
    pub workers: usize,
    #[serde(default = "daily_cost")]
    pub daily_microdollars: i64,
    #[serde(default = "daily_calls")]
    pub daily_calls: i64,
    pub dashboard_dir: Option<PathBuf>,
    pub repositories: Vec<RepositoryConfig>,
    pub reader: AppConfig,
    pub reviewer: Option<AppConfig>,
    pub steward: Option<AppConfig>,
    pub approver: Option<AppConfig>,
    pub shipper: Option<AppConfig>,
    pub review_model: ProviderConfig,
    pub verification_model: Option<ProviderConfig>,
    pub repair_model: Option<ProviderConfig>,
    #[serde(default)]
    pub send_actions_log: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryConfig {
    pub id: i64,
    #[serde(default = "base_branches")]
    pub base_branches: Vec<String>,
}

pub struct Apps {
    pub reader: App,
    pub reviewer: Option<App>,
    pub steward: Option<App>,
    pub approver: Option<App>,
    pub shipper: Option<App>,
}

pub struct Models {
    pub review: Provider,
    pub verification: Option<Provider>,
    pub repair: Option<Provider>,
}

impl Config {
    pub async fn load(path: &Path) -> Result<Self> {
        let raw = tokio::fs::read_to_string(path)
            .await
            .context("read operator configuration")?;
        let config: Self =
            toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid operator TOML"))?;
        ensure!(
            (2..=16).contains(&config.workers)
                && (1..=10_000_000_000).contains(&config.daily_microdollars)
                && (1..=10_000).contains(&config.daily_calls)
                && !config.repositories.is_empty(),
            "invalid operator limits or repository scope"
        );
        let ids: HashSet<_> = config.repositories.iter().map(|repo| repo.id).collect();
        ensure!(
            ids.len() == config.repositories.len()
                && config.repositories.iter().all(|repo| {
                    repo.id > 0
                        && !repo.base_branches.is_empty()
                        && repo.base_branches.iter().all(|branch| {
                            !branch.is_empty()
                                && branch.len() <= 200
                                && !branch.chars().any(char::is_control)
                        })
                }),
            "invalid repository scope"
        );
        let app_configs: Vec<_> = std::iter::once(&config.reader)
            .chain(
                [
                    &config.reviewer,
                    &config.steward,
                    &config.approver,
                    &config.shipper,
                ]
                .into_iter()
                .flatten(),
            )
            .collect();
        ensure!(
            app_configs
                .iter()
                .map(|app| app.app_id)
                .collect::<HashSet<_>>()
                .len()
                == app_configs.len()
                && app_configs
                    .iter()
                    .map(|app| app.bot_login.to_ascii_lowercase())
                    .collect::<HashSet<_>>()
                    .len()
                    == app_configs.len(),
            "use separate GitHub Apps for each configured role"
        );
        Ok(config)
    }

    pub async fn apps(&self) -> Result<Apps> {
        async fn optional(config: &Option<AppConfig>) -> Result<Option<App>> {
            match config {
                Some(config) => Ok(Some(App::load(config.clone()).await?)),
                None => Ok(None),
            }
        }
        Ok(Apps {
            reader: App::load(self.reader.clone()).await?,
            reviewer: optional(&self.reviewer).await?,
            steward: optional(&self.steward).await?,
            approver: optional(&self.approver).await?,
            shipper: optional(&self.shipper).await?,
        })
    }

    pub fn models(&self) -> Result<Models> {
        let review = Provider::new(self.review_model.clone())?;
        let repair = self.repair_model.clone().map(Provider::new).transpose()?;
        let verification = self
            .verification_model
            .clone()
            .map(Provider::new)
            .transpose()?;
        if let Some(verifier) = &verification {
            ensure!(
                verifier.distinct_from(&review)
                    && repair
                        .as_ref()
                        .is_none_or(|repair| verifier.distinct_from(repair)),
                "verifier must use a different provider or model from review and repair"
            );
        }
        Ok(Models {
            review,
            verification,
            repair,
        })
    }
}

pub fn required_env(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("export {name} before running Open Ship AI"))
}

fn default_listen() -> SocketAddr {
    ([127, 0, 0, 1], 7934).into()
}
fn database() -> String {
    "OPEN_SHIP_DATABASE_URL".into()
}
fn dashboard_token() -> String {
    "OPEN_SHIP_DASHBOARD_TOKEN".into()
}
fn webhook_secret() -> String {
    "OPEN_SHIP_WEBHOOK_SECRET".into()
}
fn base_branches() -> Vec<String> {
    vec!["main".into()]
}
fn workers() -> usize {
    3
}
fn daily_cost() -> i64 {
    2_000_000
}
fn daily_calls() -> i64 {
    40
}
