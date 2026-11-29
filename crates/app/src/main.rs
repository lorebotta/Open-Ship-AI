mod analysis;
mod config;
mod conflict;
#[cfg(test)]
mod e2e;
mod http;
mod jobs;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use config::{Config, required_env};
use jobs::Service;
use serde_json::{Value, json};
use ship_core::{EffectivePolicy, Intent, POLICY_PATH, Sha, Target};
use ship_integrations::{
    github::GitHub,
    model::{Provider, ProviderConfig},
};
use ship_store::Store;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{Notify, watch};

#[derive(Parser)]
#[command(version, about = "Open Ship AI · Review. Fix. Approve. Ship.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Receive signed GitHub events and run the persistent workers
    Serve {
        #[arg(short, long, default_value = "open-ship.toml")]
        config: PathBuf,
    },
    /// Validate a repository policy without network access
    CheckPolicy {
        #[arg(default_value = POLICY_PATH)]
        file: PathBuf,
    },
    /// Read the configured database and list recent job outcomes
    Jobs {
        #[arg(long, default_value = "OPEN_SHIP_DATABASE_URL")]
        database_env: String,
        #[arg(long, default_value_t = 30)]
        limit: i64,
    },
    /// Analyze a GitHub pull_request event with a read-only Actions token
    Actions {
        #[arg(long, env = "GITHUB_EVENT_PATH")]
        event: PathBuf,
        #[arg(long, default_value = "open-ship-model.toml")]
        model_config: PathBuf,
        #[arg(long, default_value = "open-ship-review.json")]
        output: PathBuf,
    },
    /// Generate an exact-SHA GitHub comment command
    Comment { action: String, sha: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::Serve { config } => serve(Config::load(&config).await?).await?,
        Command::CheckPolicy { file } => {
            let raw = tokio::fs::read_to_string(file)
                .await
                .context("read repository policy")?;
            EffectivePolicy::parse(Some(&raw))?;
            println!("Repository policy is valid.");
        }
        Command::Jobs {
            database_env,
            limit,
        } => {
            let jobs = Store::open(&required_env(&database_env)?)
                .await?
                .jobs(limit)
                .await?;
            println!("{}", serde_json::to_string_pretty(&jobs)?);
        }
        Command::Actions {
            event,
            model_config,
            output,
        } => {
            let raw = tokio::fs::read_to_string(model_config)
                .await
                .context("read Actions model TOML")?;
            let cfg: ProviderConfig =
                toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid Actions model TOML"))?;
            let provider = Provider::new(cfg)?;
            let raw = tokio::fs::read(event).await.context("read Actions event")?;
            ensure!(raw.len() <= 1_048_576, "Actions event exceeds maximum size");
            let event: Value = serde_json::from_slice(&raw)?;
            let report = actions_review(&event, &provider).await?;
            tokio::fs::write(output, serde_json::to_vec_pretty(&report)?).await?;
        }
        Command::Comment { action, sha } => {
            let command = format!("/open-ship {action} {sha}");
            let Some((intent, head)) = Intent::command(&command) else {
                bail!(
                    "expected review, fix, approve, ship, or cancel followed by a full commit SHA"
                );
            };
            println!("/open-ship {} {head}", intent.as_str());
        }
    }
    Ok(())
}

async fn actions_review(event: &Value, provider: &Provider) -> Result<Value> {
    let text_at = |pointer: &str| {
        event
            .pointer(pointer)
            .and_then(Value::as_str)
            .context("missing event field")
    };
    let head =
        Sha::try_from(text_at("/pull_request/head/sha")?.to_owned()).map_err(anyhow::Error::msg)?;
    let t = Target {
        repository_id: event["repository"]["id"]
            .as_i64()
            .context("missing repository ID")?,
        installation_id: 1, // Only used for target validation with an Actions token.
        owner: text_at("/repository/owner/login")?.to_owned(),
        repo: text_at("/repository/name")?.to_owned(),
        pr: event["number"].as_u64().context("missing PR number")?,
        head,
    };
    ensure!(t.valid(), "invalid Actions target");
    let github = GitHub::new()?.from_actions_token(required_env("GITHUB_TOKEN")?);
    let pull = github.pull(&t).await?;
    if !pull.current(&t) || pull.draft || !pull.same_repository(&t) {
        return Ok(
            json!({"state": "skipped", "reason": "Requires an open, current, same-repository PR."}),
        );
    }
    let raw_policy = github.text_at(&t, POLICY_PATH, &pull.base.sha).await?;
    let policy = EffectivePolicy::parse(raw_policy.as_deref())?;
    if !policy.rules.review_on_push
        || policy.rules.verify_reviews
        || pull.changed_files > policy.rules.max_files
        || pull.additions.saturating_add(pull.deletions) > policy.rules.max_changed_lines
    {
        return Ok(
            json!({"state": "skipped", "reason": "Trusted policy requires a server worker or a smaller PR."}),
        );
    }
    let files = github.files(&t, &pull).await?;
    let input = analysis::review_input(&policy, &files);
    let review = analysis::review(provider, &input).await?;
    let current = github.pull(&t).await?;
    ship_integrations::github::confirm_fixed_snapshot(&pull, &current, &t)?;
    Ok(
        json!({"state": "succeeded", "mode": "observe", "target": t, "review": review, "omitted_files": input.omitted}),
    )
}

async fn serve(config: Config) -> Result<()> {
    let webhook = required_env(&config.webhook_secret_env)?;
    let token = required_env(&config.dashboard_token_env)?;
    ensure!(
        webhook.len() >= 32
            && token.len() >= 32
            && webhook != token
            && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "configure separate secrets of at least 32 bytes"
    );
    let (apps, store) = tokio::try_join!(config.apps(), async {
        Store::open(&required_env(&config.database_url_env)?).await
    })?;
    let models = config.models()?;
    let wake = Arc::new(Notify::new());
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let state = http::HttpState {
        store: store.clone(),
        repositories: config.repositories.iter().map(|repo| repo.id).collect(),
        installation: apps.reader.config.installation_id,
        secret: webhook.into(),
        bearer: token.into(),
        wake: wake.clone(),
    };
    let router = http::router(state, config.dashboard_dir.clone());
    let workers = config.workers;
    let service = Arc::new(Service {
        config,
        apps,
        models,
        github: GitHub::new()?,
        store,
        wake,
    });
    let (stop, signal) = watch::channel(false);
    let tasks: Vec<_> = (0..workers)
        .map(|index| tokio::spawn(service.clone().worker(index == 0, signal.clone())))
        .collect();
    tracing::info!(address = %listener.local_addr()?, "Open Ship AI is accepting requests");
    let on_shutdown = stop.clone();
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown().await;
            let _ = on_shutdown.send(true);
        })
        .await;
    let _ = stop.send(true);
    for task in tasks {
        let _ = task.await;
    }
    result?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = signal.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
