use anyhow::{Context, Result};
use serde::Serialize;
use ship_core::JobSpec;
use sqlx::{AnyPool, Row, any::AnyPoolOptions};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MAX_ATTEMPTS: i64 = 3;
const LEASE_SECONDS: i64 = 240;

#[derive(Clone)]
pub struct Store(AnyPool);

pub struct Lease {
    pub id: String,
    pub token: String,
    pub attempt: i64,
    pub spec: JobSpec,
}

#[derive(Debug, Serialize)]
pub struct JobView {
    pub id: String,
    pub repository: String,
    pub pr: i64,
    pub head: String,
    pub intent: String,
    pub state: String,
    pub attempt: i64,
    pub updated_at: i64,
    pub outcome: Option<String>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

impl Store {
    pub async fn open(url: &str) -> Result<Self> {
        anyhow::ensure!(
            url.starts_with("sqlite:")
                || url.starts_with("postgres:")
                || url.starts_with("postgresql:"),
            "database must be SQLite or PostgreSQL"
        );
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(if url.contains(":memory:") { 1 } else { 8 })
            .connect(url)
            .await
            .context("open job database")?;
        let mut tx = pool.begin().await?;
        if !url.starts_with("sqlite:") {
            sqlx::query("SELECT pg_advisory_xact_lock(265198187)")
                .execute(&mut *tx)
                .await?;
        }
        for statement in [
            "CREATE TABLE IF NOT EXISTS deliveries (digest TEXT PRIMARY KEY, received_at BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY, repository_id BIGINT NOT NULL, repository TEXT NOT NULL,
                pr BIGINT NOT NULL, head TEXT NOT NULL, intent TEXT NOT NULL, event_key TEXT NOT NULL,
                spec TEXT NOT NULL, state TEXT NOT NULL, attempt BIGINT NOT NULL,
                available_at BIGINT NOT NULL, updated_at BIGINT NOT NULL,
                lease_until BIGINT, lease_token TEXT, cancel_requested BIGINT NOT NULL DEFAULT 0,
                outcome TEXT, UNIQUE (repository_id, pr, head, intent, event_key)
            )",
            "CREATE INDEX IF NOT EXISTS jobs_queue ON jobs (state, available_at, updated_at)",
            "CREATE UNIQUE INDEX IF NOT EXISTS one_active_job_per_pr
                ON jobs (repository_id, pr) WHERE state = 'running' AND intent <> 'cancel'",
            "CREATE TABLE IF NOT EXISTS reports (job_id TEXT PRIMARY KEY REFERENCES jobs(id), data TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS budgets (repository_id BIGINT NOT NULL, day BIGINT NOT NULL,
                cost BIGINT NOT NULL, calls BIGINT NOT NULL, PRIMARY KEY (repository_id, day))",
            "CREATE TABLE IF NOT EXISTS mutations (
                repository_id BIGINT NOT NULL, pr BIGINT NOT NULL, head TEXT NOT NULL,
                operation TEXT NOT NULL, job_id TEXT NOT NULL, created_at BIGINT NOT NULL,
                result_head TEXT, state TEXT NOT NULL,
                PRIMARY KEY (repository_id, pr, head, operation)
            )",
        ] {
            sqlx::query(statement).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(Self(pool))
    }

    pub async fn enqueue(&self, delivery_digest: &str, spec: &JobSpec) -> Result<bool> {
        let mut tx = self.0.begin().await?;
        let time = now();
        let receipt = sqlx::query(
            "INSERT INTO deliveries (digest, received_at)
            VALUES ($1, $2) ON CONFLICT (digest) DO NOTHING",
        )
        .bind(delivery_digest)
        .bind(time)
        .execute(&mut *tx)
        .await?;
        if receipt.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        let target = &spec.target;
        let event_key = spec.comment_id.map_or_else(
            || {
                spec.failed_check
                    .as_ref()
                    .or(spec.passed_check.as_ref())
                    .map_or_else(String::new, |name| {
                        format!("check:{}:{name}", spec.check_app_id.unwrap_or_default())
                    })
            },
            |id| format!("comment:{id}"),
        );
        let result = sqlx::query("INSERT INTO jobs
            (id, repository_id, repository, pr, head, intent, event_key, spec, state, attempt, available_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'queued', 0, $9, $10)
            ON CONFLICT (repository_id, pr, head, intent, event_key) DO NOTHING")
            .bind(Uuid::new_v4().to_string()).bind(target.repository_id)
            .bind(format!("{}/{}", target.owner, target.repo)).bind(i64::try_from(target.pr)?)
            .bind(target.head.to_string()).bind(spec.intent.as_str()).bind(event_key)
            .bind(serde_json::to_string(spec)?).bind(time).bind(time)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn claim(&self, control: bool) -> Result<Option<Lease>> {
        let time = now();
        // A remote write that might have landed is terminal. Replaying it could duplicate it.
        sqlx::query(
            "UPDATE jobs SET state = CASE
              WHEN EXISTS (SELECT 1 FROM mutations WHERE job_id = jobs.id) THEN 'needs_attention'
              WHEN cancel_requested = 1 THEN 'cancelled'
              WHEN attempt >= $1 THEN 'failed' ELSE 'queued' END,
              lease_until = NULL, lease_token = NULL, updated_at = $2
            WHERE state = 'running' AND lease_until <= $3",
        )
        .bind(MAX_ATTEMPTS)
        .bind(time)
        .bind(time)
        .execute(&self.0)
        .await?;
        let token = Uuid::new_v4().to_string();
        let result = sqlx::query("UPDATE jobs SET state = 'running', attempt = attempt + 1,
                lease_token = $1, lease_until = $2, updated_at = $3
            WHERE id = (SELECT candidate.id FROM jobs AS candidate
                WHERE candidate.state = 'queued' AND candidate.available_at <= $4
                    AND (CASE WHEN candidate.intent = 'cancel' THEN 1 ELSE 0 END) = $5
                    AND (candidate.intent = 'cancel' OR NOT EXISTS (
                        SELECT 1 FROM jobs AS active WHERE active.repository_id = candidate.repository_id
                        AND active.pr = candidate.pr AND active.state = 'running' AND active.intent <> 'cancel'))
                ORDER BY CASE candidate.intent WHEN 'cancel' THEN 0 ELSE 1 END,
                    candidate.available_at, candidate.updated_at, candidate.id LIMIT 1)
            AND state = 'queued' RETURNING id, spec, attempt")
            .bind(&token).bind(time + LEASE_SECONDS).bind(time).bind(time).bind(i64::from(control))
            .fetch_optional(&self.0).await;
        let row = match result {
            Ok(row) => row,
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        row.map(|row| {
            Ok(Lease {
                id: row.try_get("id")?,
                token,
                attempt: row.try_get("attempt")?,
                spec: serde_json::from_str(row.try_get("spec")?)?,
            })
        })
        .transpose()
    }

    pub async fn cancelled(&self, job: &Lease) -> Result<bool> {
        let active: Option<i64> = sqlx::query_scalar(
            "SELECT cancel_requested FROM jobs
            WHERE id = $1 AND lease_token = $2 AND state = 'running' AND lease_until > $3",
        )
        .bind(&job.id)
        .bind(&job.token)
        .bind(now())
        .fetch_optional(&self.0)
        .await?;
        Ok(active != Some(0))
    }

    pub async fn cancel_target(&self, job: &Lease) -> Result<u64> {
        let target = &job.spec.target;
        let mut tx = self.0.begin().await?;
        let changed = sqlx::query(
            "UPDATE jobs SET cancel_requested = 1,
              state = CASE state WHEN 'queued' THEN 'cancelled' ELSE state END, updated_at = $1
            WHERE repository_id = $2 AND pr = $3 AND head = $4 AND intent <> 'cancel'
                AND state IN ('queued', 'running') AND cancel_requested = 0",
        )
        .bind(now())
        .bind(target.repository_id)
        .bind(i64::try_from(target.pr)?)
        .bind(target.head.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(changed)
    }

    pub async fn claim_write(&self, job: &Lease, operation: &str) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO mutations
            (repository_id, pr, head, operation, job_id, created_at, state)
            SELECT repository_id, pr, head, $1, id, $2, 'pending' FROM jobs
            WHERE id = $3 AND lease_token = $4 AND cancel_requested = 0
                AND state = 'running' AND lease_until > $5
            ON CONFLICT (repository_id, pr, head, operation) DO NOTHING",
        )
        .bind(operation)
        .bind(now())
        .bind(&job.id)
        .bind(&job.token)
        .bind(now())
        .execute(&self.0)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn complete_write(
        &self,
        job: &Lease,
        operation: &str,
        head: Option<String>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE mutations SET state = 'complete', result_head = $1
            WHERE job_id = $2 AND operation = $3",
        )
        .bind(head)
        .bind(&job.id)
        .bind(operation)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    pub async fn steward_history(&self, job: &Lease) -> Result<bool> {
        let t = &job.spec.target;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mutations WHERE repository_id = $1
            AND pr = $2 AND (result_head = $3 OR state = 'pending') AND operation = 'fix'",
        )
        .bind(t.repository_id)
        .bind(i64::try_from(t.pr)?)
        .bind(t.head.to_string())
        .fetch_one(&self.0)
        .await?;
        Ok(count != 0)
    }

    pub async fn repair_count(&self, job: &Lease) -> Result<i64> {
        let t = &job.spec.target;
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM mutations
            WHERE repository_id = $1 AND pr = $2 AND operation = 'fix'",
        )
        .bind(t.repository_id)
        .bind(i64::try_from(t.pr)?)
        .fetch_one(&self.0)
        .await?)
    }

    pub async fn finish(&self, job: &Lease, state: &str, outcome: &str) -> Result<()> {
        anyhow::ensure!(
            matches!(
                state,
                "succeeded" | "skipped" | "failed" | "cancelled" | "needs_attention"
            ),
            "invalid terminal state"
        );
        sqlx::query(
            "UPDATE jobs SET
            state = CASE WHEN cancel_requested = 1 AND NOT EXISTS
                (SELECT 1 FROM mutations WHERE job_id = jobs.id) THEN 'cancelled' ELSE $1 END,
            outcome = CASE WHEN cancel_requested = 1 AND NOT EXISTS
                (SELECT 1 FROM mutations WHERE job_id = jobs.id) THEN 'Cancelled' ELSE $2 END,
            updated_at = $3, lease_token = NULL, lease_until = NULL WHERE id = $4 AND lease_token = $5",
        )
        .bind(state)
        .bind(outcome)
        .bind(now())
        .bind(&job.id)
        .bind(&job.token)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    pub async fn retry(&self, job: &Lease, outcome: &str) -> Result<()> {
        let writes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mutations WHERE job_id = $1")
            .bind(&job.id)
            .fetch_one(&self.0)
            .await?;
        if writes > 0 {
            return self.finish(job, "needs_attention", outcome).await;
        }
        if self.cancelled(job).await? {
            return self.finish(job, "cancelled", "Cancelled").await;
        }
        if job.attempt >= MAX_ATTEMPTS {
            return self.finish(job, "failed", outcome).await;
        }
        let time = now();
        sqlx::query(
            "UPDATE jobs SET state = 'queued', outcome = $1, updated_at = $2,
                available_at = $3, lease_token = NULL, lease_until = NULL
            WHERE id = $4 AND lease_token = $5 AND cancel_requested = 0",
        )
        .bind(outcome)
        .bind(time)
        .bind(time + 2_i64.pow(job.attempt as u32) * 5)
        .bind(&job.id)
        .bind(&job.token)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    pub async fn reserve(
        &self,
        repository_id: i64,
        cost: i64,
        daily_cost: i64,
        daily_calls: i64,
    ) -> Result<bool> {
        if cost > daily_cost || daily_calls < 1 {
            return Ok(false);
        }
        let result = sqlx::query(
            "INSERT INTO budgets (repository_id, day, cost, calls)
            VALUES ($1, $2, $3, 1)
            ON CONFLICT (repository_id, day) DO UPDATE SET
                cost = budgets.cost + excluded.cost, calls = budgets.calls + 1
            WHERE budgets.cost + excluded.cost <= $4 AND budgets.calls < $5",
        )
        .bind(repository_id)
        .bind(now() / 86_400)
        .bind(cost)
        .bind(daily_cost)
        .bind(daily_calls)
        .execute(&self.0)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn report(&self, job: &Lease, data: &serde_json::Value) -> Result<()> {
        sqlx::query(
            "INSERT INTO reports (job_id, data) SELECT id, $1 FROM jobs
            WHERE id = $2 AND lease_token = $3 AND state = 'running' AND cancel_requested = 0
            ON CONFLICT (job_id) DO UPDATE SET data = excluded.data",
        )
        .bind(serde_json::to_string(data)?)
        .bind(&job.id)
        .bind(&job.token)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    pub async fn ready(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.0).await?;
        Ok(())
    }

    pub async fn counts(&self) -> Result<Vec<(String, i64)>> {
        let rows = sqlx::query("SELECT state, COUNT(*) AS count FROM jobs GROUP BY state")
            .fetch_all(&self.0)
            .await?;
        rows.into_iter()
            .map(|row| Ok((row.try_get("state")?, row.try_get("count")?)))
            .collect()
    }

    pub async fn audit(&self, id: &str) -> Result<Option<serde_json::Value>> {
        let job =
            sqlx::query("SELECT spec, state, outcome, attempt, updated_at FROM jobs WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.0)
                .await?;
        let Some(job) = job else {
            return Ok(None);
        };
        let spec: JobSpec = serde_json::from_str(job.try_get("spec")?)?;
        let writes = sqlx::query("SELECT operation, created_at, state, result_head FROM mutations WHERE job_id = $1 ORDER BY created_at, operation")
            .bind(id).fetch_all(&self.0).await?;
        let mutations = writes
            .into_iter()
            .map(|row| -> Result<_> {
                Ok(serde_json::json!({
                    "operation": row.try_get::<String, _>("operation")?,
                    "created_at": row.try_get::<i64, _>("created_at")?,
                    "state": row.try_get::<String, _>("state")?,
                    "result_head": row.try_get::<Option<String>, _>("result_head")?,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(serde_json::json!({
            "id": id, "spec": spec, "mutations": mutations, "report": self.job_report(id).await?,
            "state": job.try_get::<String, _>("state")?, "outcome": job.try_get::<Option<String>, _>("outcome")?,
            "attempt": job.try_get::<i64, _>("attempt")?, "updated_at": job.try_get::<i64, _>("updated_at")?,
        })))
    }

    async fn job_report(&self, id: &str) -> Result<Option<serde_json::Value>> {
        let report: Option<String> =
            sqlx::query_scalar("SELECT data FROM reports WHERE job_id = $1")
                .bind(id)
                .fetch_optional(&self.0)
                .await?;
        Ok(report.map(|data| serde_json::from_str(&data)).transpose()?)
    }

    pub async fn jobs(&self, limit: i64) -> Result<Vec<JobView>> {
        let rows = sqlx::query(
            "SELECT id, repository, pr, head, intent, state, attempt, updated_at, outcome
                FROM jobs ORDER BY updated_at DESC, id DESC LIMIT $1",
        )
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.0)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(JobView {
                    id: row.try_get("id")?,
                    repository: row.try_get("repository")?,
                    pr: row.try_get("pr")?,
                    head: row.try_get("head")?,
                    intent: row.try_get("intent")?,
                    state: row.try_get("state")?,
                    attempt: row.try_get("attempt")?,
                    updated_at: row.try_get("updated_at")?,
                    outcome: row.try_get("outcome")?,
                })
            })
            .collect()
    }
}
