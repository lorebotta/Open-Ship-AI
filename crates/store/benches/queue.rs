use ship_core::{Intent, JobSpec, Sha, Target};
use ship_store::Store;
use std::time::Instant;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let store = Store::open("sqlite::memory:").await?;
    let mut spec = JobSpec {
        target: Target {
            repository_id: 1,
            installation_id: 1,
            owner: "example".into(),
            repo: "repository".into(),
            pr: 1,
            head: Sha::try_from("a".repeat(40)).map_err(anyhow::Error::msg)?,
        },
        intent: Intent::Review,
        actor: None,
        actor_id: None,
        comment_id: None,
        failed_check: None,
        passed_check: None,
        check_app_id: None,
    };
    const N: u64 = 2000;
    let start = Instant::now();
    for index in 1..=N {
        spec.target.pr = index;
        anyhow::ensure!(store.enqueue(&index.to_string(), &spec).await?);
        let lease = store
            .claim(false)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing lease"))?;
        store.finish(&lease, "succeeded", "benchmark").await?;
    }
    let elapsed = start.elapsed();
    println!(
        "{N} enqueue/claim/finish cycles in {elapsed:?} ({:.0} cycles/s)",
        N as f64 / elapsed.as_secs_f64()
    );
    Ok(())
}
