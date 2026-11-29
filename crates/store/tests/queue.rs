use ship_core::{Intent, JobSpec, Sha, Target};
use ship_store::Store;

fn job(pr: u64, intent: Intent) -> JobSpec {
    JobSpec {
        target: Target {
            repository_id: 13,
            installation_id: 15,
            owner: "example".into(),
            repo: "repository".into(),
            pr,
            head: Sha::try_from("a".repeat(40)).unwrap(),
        },
        intent,
        actor: None,
        actor_id: None,
        comment_id: None,
        failed_check: None,
        passed_check: None,
        check_app_id: None,
    }
}

async fn exercise(url: &str) {
    let store = Store::open(url).await.unwrap();
    let review = job(21, Intent::Review);
    let fix = job(21, Intent::Fix);
    let cancel = job(21, Intent::Cancel);
    assert!(store.enqueue("1", &review).await.unwrap());
    assert!(!store.enqueue("1", &fix).await.unwrap());
    assert!(!store.enqueue("2", &review).await.unwrap());
    let (left, right) = tokio::join!(store.claim(false), store.claim(false));
    let active = match (left.unwrap(), right.unwrap()) {
        (Some(job), None) | (None, Some(job)) => job,
        _ => panic!("expected exactly one lease"),
    };
    assert!(store.enqueue("3", &fix).await.unwrap());
    assert!(store.enqueue("4", &cancel).await.unwrap());
    assert!(store.claim(false).await.unwrap().is_none());
    let control = store.claim(true).await.unwrap().unwrap();
    assert_eq!(store.cancel_target(&control).await.unwrap(), 2);
    assert!(!store.claim_write(&active, "review").await.unwrap());
    store.finish(&active, "skipped", "ended").await.unwrap();
    store
        .finish(&control, "succeeded", "cancelled outstanding jobs")
        .await
        .unwrap();
    let audit = store.audit(&active.id).await.unwrap().unwrap();
    assert_eq!(audit["state"], "cancelled");

    assert!(store.enqueue("5", &job(22, Intent::Fix)).await.unwrap());
    let write = store.claim(false).await.unwrap().unwrap();
    assert!(store.claim_write(&write, "fix").await.unwrap());
    assert!(!store.claim_write(&write, "fix").await.unwrap());
    store.retry(&write, "remote reply lost").await.unwrap();
    assert_eq!(
        store.audit(&write.id).await.unwrap().unwrap()["state"],
        "needs_attention"
    );
    assert!(store.claim(false).await.unwrap().is_none());

    let (a, b) = tokio::join!(store.reserve(13, 7, 10, 2), store.reserve(13, 7, 10, 2));
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(store.reserve(13, 2, 10, 2).await.unwrap());
    assert!(!store.reserve(13, 0, 10, 2).await.unwrap());
}

#[tokio::test]
async fn sqlite_persists_and_enforces_leases() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite:{}?mode=rwc",
        dir.path()
            .join("queue.db")
            .display()
            .to_string()
            .replace('\\', "/")
    );
    exercise(&url).await;
    let recovered = Store::open(&url).await.unwrap();
    assert_eq!(recovered.jobs(20).await.unwrap().len(), 4);
}

#[tokio::test]
#[ignore = "set OPEN_SHIP_TEST_POSTGRES to a fresh disposable database"]
async fn postgres_enforces_the_same_invariants() {
    let url = std::env::var("OPEN_SHIP_TEST_POSTGRES").expect("test database URL");
    exercise(&url).await;
}
