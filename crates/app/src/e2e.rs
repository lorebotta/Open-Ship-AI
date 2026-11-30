use crate::{
    config::Config,
    http::{HttpState, router},
    jobs::Service,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use rsa::{
    RsaPrivateKey,
    pkcs8::{EncodePrivateKey, LineEnding},
};
use serde_json::{Value, json};
use sha2::Sha256;
use ship_core::Mode;
use ship_integrations::github::GitHub;
use ship_store::Store;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, watch};

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ROOT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const DIRECTORY: &str = "dddddddddddddddddddddddddddddddddddddddd";
const POLICY: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const SOURCE: &str = "ffffffffffffffffffffffffffffffffffffffff";
const SECRET: &str = "test-only-secret-for-fixture-webhooks";
const BEARER: &str = "test-only-operations-dashboard-token";
const RULES: &str = r#"
mode = "active"
verify_reviews = true
allow_fix = true
fix_on_failed_check = true
allow_approval = true
approve_on_check_success = true
allow_ship = true
repair_paths = ["src/**"]
approval_paths = ["src/**"]
[[checks]]
name = "CI"
app_id = 42
"#;

#[derive(Default)]
struct Fake {
    writes: Mutex<Vec<(Method, String, Value)>>,
    failing: bool,
    finding: bool,
    stale_on_recheck: bool,
    pulls: std::sync::atomic::AtomicUsize,
}

fn user() -> Value {
    json!({"login": "maintainer", "id": 9, "type": "User"})
}

async fn github_or_model(State(fake): State<Arc<Fake>>, incoming: Request) -> Response {
    let (parts, body) = incoming.into_parts();
    let body = to_bytes(body, 100_000).await.unwrap();
    let path = parts.uri.path();
    let repo = "repos/acme/repo";
    let at = |suffix: &str| path == format!("/{repo}/{suffix}");
    let input: Value = serde_json::from_slice(&body).unwrap_or_default();
    let result = match parts.method {
        Method::POST if path.starts_with("/app/installations/") => {
            assert_eq!(input["repository_ids"], json!([6]));
            json!({"token": "fake-installation-token"})
        }
        Method::POST if path == "/api/chat" => {
            let model = input["model"].as_str().unwrap();
            let result = match model {
                "reviewer" if fake.finding => json!({
                    "summary": "One source file reviewed.",
                    "findings": [{"path":"src/lib.rs","line":1,"severity":"medium",
                        "message":"Preserve the caller's expected return value."}]
                }),
                "reviewer" => json!({"summary": "One source file reviewed.", "findings": []}),
                "verifier" => {
                    json!({"risk":"low", "safe_to_approve":true, "rationale":"Bounded change."})
                }
                "repairer" => json!({"path":"src/lib.rs", "content":"fn number() -> u32 { 3 }\n",
                    "explanation":"Return the correct number."}),
                _ => panic!("unexpected model"),
            };
            json!({"done":true,"done_reason":"stop","message":{"content":result.to_string()}})
        }
        Method::GET if at("pulls/7") => {
            let call = fake
                .pulls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let head = if fake.stale_on_recheck && call > 0 {
                SOURCE
            } else {
                HEAD
            };
            json!({"state": "open", "draft":false, "title":"Update result",
                "head":{"sha":head,"ref":"topic","repo":{"id":6}},
                "base":{"sha":BASE,"ref":"main","repo":{"id":6}},
                "user":{"login":"contributor","id":5,"type":"User"},
                "changed_files":1,"additions":1,"deletions":1,
                "mergeable":true,"mergeable_state":"clean"})
        }
        Method::GET if at(&format!("git/commits/{BASE}")) || at(&format!("git/commits/{HEAD}")) => {
            json!({"tree":{"sha":ROOT}})
        }
        Method::GET if at(&format!("git/trees/{ROOT}")) => {
            if parts.uri.query() == Some("recursive=1") {
                json!({"tree":[{"path":"src/lib.rs","mode":"100644","sha":SOURCE}], "truncated":false})
            } else {
                json!({"tree":[{"path":".github","mode":"040000","sha":DIRECTORY}], "truncated":false})
            }
        }
        Method::GET if at(&format!("git/trees/{DIRECTORY}")) => {
            json!({"tree":[{"path":"open-ship.toml","mode":"100644","sha":POLICY}], "truncated":false})
        }
        Method::GET if at(&format!("git/blobs/{POLICY}")) || at(&format!("git/blobs/{SOURCE}")) => {
            let (sha, content) = if path.ends_with(POLICY) {
                (POLICY, RULES)
            } else {
                (SOURCE, "fn number() -> u32 { 2 }\n")
            };
            json!({"sha":sha,"encoding":"base64","content":STANDARD.encode(content),"size":content.len()})
        }
        Method::GET if at(&format!("compare/{BASE}...{HEAD}")) => {
            json!({"files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":1,
                "patch":"@@ -1 +1 @@\n-fn number() -> u32 { 1 }\n+fn number() -> u32 { 2 }"}]})
        }
        Method::GET if at("branches/main") || at("branches/topic") => {
            json!({"protected": at("branches/main")})
        }
        Method::GET if at(&format!("commits/{HEAD}/check-runs")) => {
            let conclusion = if fake.failing { "failure" } else { "success" };
            json!({"total_count":1,"check_runs":[{"id":11,"name":"CI","head_sha":HEAD,
                "status":"completed","conclusion":conclusion,"app":{"id":42,"slug":"ci-app"}}]})
        }
        Method::GET if at("pulls/7/reviews") => {
            json!([{"user":user(),"state":"APPROVED","commit_id":HEAD}])
        }
        Method::GET if at("pulls/7/commits") => {
            json!([{"author":user(),"committer":user(),"commit":{"message":"change"}}])
        }
        Method::GET if at("collaborators/maintainer/permission") => {
            json!({"permission":"write","user":user()})
        }
        Method::GET if at("issues/comments/30") || at("issues/comments/31") => {
            let verb = if at("issues/comments/30") {
                "approve"
            } else {
                "ship"
            };
            json!({"user":user(),"body":format!("/open-ship {verb} {HEAD}"),
                "issue_url":format!("http://{}/{repo}/issues/7", parts.headers["host"].to_str().unwrap())})
        }
        Method::POST if at("pulls/7/reviews") => {
            fake.writes
                .lock()
                .unwrap()
                .push((parts.method, path.to_owned(), input.clone()));
            json!({"id":12,"commit_id":input["commit_id"]})
        }
        Method::POST if at("check-runs") => {
            fake.writes
                .lock()
                .unwrap()
                .push((parts.method, path.to_owned(), input.clone()));
            json!({"id":14,"head_sha":input["head_sha"]})
        }
        Method::PUT if at("pulls/7/merge") => {
            fake.writes
                .lock()
                .unwrap()
                .push((parts.method, path.to_owned(), input));
            json!({"merged":true,"sha":SOURCE})
        }
        Method::POST if path == "/graphql" => {
            fake.writes
                .lock()
                .unwrap()
                .push((parts.method, path.to_owned(), input));
            json!({"data":{"createCommitOnBranch":{"commit":{"oid":SOURCE}}}})
        }
        _ => return (StatusCode::BAD_REQUEST, format!("unexpected route {path}")).into_response(),
    };
    Json(result).into_response()
}

async fn start(app: Router) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        addr,
        tokio::spawn(async move { axum::serve(listener, app).await }),
    )
}

fn event(action: &str) -> (&str, Value) {
    let mut event = json!({"installation":{"id":16},
        "repository":{"id":6,"name":"repo","owner":{"login":"acme"}}});
    let pr = json!({"number":7,"head":{"sha":HEAD}});
    let kind = match action {
        "review" => {
            event["action"] = json!("opened");
            event["pull_request"] = pr;
            "pull_request"
        }
        "fix" | "trusted-check" | "untrusted-check" => {
            event["action"] = json!("completed");
            let conclusion = if action == "fix" {
                "failure"
            } else {
                "success"
            };
            let app_id = if action == "untrusted-check" { 99 } else { 42 };
            event["check_run"] = json!({"head_sha":HEAD,"name":"CI","conclusion":conclusion,"pull_requests":[pr],"app":{"id":app_id}});
            "check_run"
        }
        "approve" | "ship" => {
            event["action"] = json!("created");
            event["issue"] = json!({"number":7,"pull_request":{}});
            event["comment"] = json!({"id":if action == "approve" {30} else {31},
                "body":format!("/open-ship {action} {HEAD}"),"user":user()});
            "issue_comment"
        }
        _ => panic!("unknown fixture action"),
    };
    (kind, event)
}

async fn send_event(
    client: &reqwest::Client,
    server: SocketAddr,
    kind: &str,
    payload: &Value,
    valid: bool,
) -> StatusCode {
    let body = payload.to_string();
    let mut signer = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    signer.update(body.as_bytes());
    let signature = if valid {
        hex::encode(signer.finalize().into_bytes())
    } else {
        "0".repeat(64)
    };
    client
        .post(format!("http://{server}/webhooks/github"))
        .header("x-github-event", kind)
        .header("x-hub-signature-256", format!("sha256={signature}"))
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn signed_webhooks_drive_guarded_github_operations() {
    let directory = tempfile::tempdir().unwrap();
    let key_path = directory.path().join("ephemeral-rsa");
    let key = tokio::task::spawn_blocking(|| {
        RsaPrivateKey::new(&mut rand::thread_rng(), 2048)
            .unwrap()
            .to_pkcs8_pem(LineEnding::LF)
            .unwrap()
    })
    .await
    .unwrap();
    tokio::fs::write(&key_path, key.as_bytes()).await.unwrap();

    for (mode, actions, failing, stale, expected_writes) in [
        (
            Mode::Observe,
            &["review", "approve", "ship"][..],
            false,
            false,
            0,
        ),
        (
            Mode::Active,
            &["review", "approve", "ship"][..],
            false,
            false,
            4,
        ),
        (Mode::Active, &["fix"][..], true, false, 1),
        (Mode::Active, &["trusted-check"][..], false, false, 1),
        (Mode::Active, &["untrusted-check"][..], false, false, 0),
        (Mode::Active, &["review"][..], false, false, 2),
        (Mode::Active, &["review"][..], false, true, 0),
    ] {
        let finding = actions == ["review"];
        let fake = Arc::new(Fake {
            failing,
            finding,
            stale_on_recheck: stale,
            ..Fake::default()
        });
        let (upstream, fake_task) = start(
            Router::new()
                .fallback(github_or_model)
                .with_state(fake.clone()),
        )
        .await;
        let endpoint = format!("http://{upstream}/api/chat");
        let key_path = key_path.display().to_string().replace('\\', "/");
        let operator = format!(
            r#"
[[repositories]]
id = 6
[reader]
app_id = 1
installation_id = 16
private_key_file = "{key_path}"
bot_login = "reader[bot]"
[reviewer]
app_id = 2
installation_id = 17
private_key_file = "{key_path}"
bot_login = "reviewer[bot]"
[steward]
app_id = 3
installation_id = 18
private_key_file = "{key_path}"
bot_login = "steward[bot]"
[approver]
app_id = 4
installation_id = 19
private_key_file = "{key_path}"
bot_login = "approver[bot]"
[shipper]
app_id = 5
installation_id = 20
private_key_file = "{key_path}"
bot_login = "shipper[bot]"
[review_model]
kind = "ollama"
model = "reviewer"
endpoint = "{endpoint}"
reserve_microdollars = 0
[verification_model]
kind = "ollama"
model = "verifier"
endpoint = "{endpoint}"
reserve_microdollars = 0
[repair_model]
kind = "ollama"
model = "repairer"
endpoint = "{endpoint}"
reserve_microdollars = 0
"#
        );
        let mut config: Config = toml::from_str(&operator).unwrap();
        config.mode = mode;
        let store = Store::open("sqlite::memory:").await.unwrap();
        let wake = Arc::new(Notify::new());
        let service = Arc::new(Service {
            github: GitHub::test_loopback(upstream).unwrap(),
            apps: config.apps().await.unwrap(),
            models: config.models().unwrap(),
            store: store.clone(),
            wake: wake.clone(),
            config,
        });
        let (stop, signal) = watch::channel(false);
        let worker = tokio::spawn(service.worker(false, signal));
        let (server, http) = start(router(
            HttpState {
                store: store.clone(),
                wake,
                installation: 16,
                repositories: Arc::from([6]),
                bearer: BEARER.into(),
                secret: SECRET.into(),
            },
            None,
        ))
        .await;
        let client = reqwest::Client::new();
        let jobs_url = format!("http://{server}/api/jobs");
        assert_eq!(
            client.get(&jobs_url).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        for action in actions {
            let (kind, payload) = event(action);
            assert_eq!(
                send_event(&client, server, kind, &payload, false).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                send_event(&client, server, kind, &payload, true).await,
                StatusCode::ACCEPTED
            );
            assert_eq!(
                send_event(&client, server, kind, &payload, true).await,
                StatusCode::NO_CONTENT
            );
            let expected_intent = match *action {
                "trusted-check" | "untrusted-check" => "approve",
                intent => intent,
            };
            let job = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let jobs = store.jobs(20).await.unwrap();
                    if let Some(job) = jobs.into_iter().find(|job| {
                        job.intent == expected_intent
                            && matches!(
                                job.state.as_str(),
                                "succeeded" | "skipped" | "failed" | "needs_attention"
                            )
                    }) {
                        break job;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("job timed out: {action} mode={mode:?}"));
            assert_eq!(
                job.state,
                if stale || *action == "untrusted-check" {
                    "skipped"
                } else {
                    "succeeded"
                },
                "{job:?}"
            );
            let audit: Value = client
                .get(format!("{jobs_url}/{}", job.id))
                .bearer_auth(BEARER)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(audit["spec"]["target"]["head"], HEAD);
        }
        stop.send(true).unwrap();
        worker.await.unwrap();
        let writes = fake.writes.lock().unwrap();
        assert_eq!(writes.len(), expected_writes, "{writes:?}");
        for (_, path, body) in writes.iter() {
            if finding && path.ends_with("/reviews") {
                assert_eq!(body["event"], "COMMENT");
                assert_eq!(body["comments"][0]["path"], "src/lib.rs");
                assert_eq!(body["comments"][0]["line"], 1);
                assert_eq!(body["comments"][0]["side"], "RIGHT");
            }
            let bound = match path.rsplit('/').next().unwrap() {
                "reviews" => &body["commit_id"],
                "check-runs" => &body["head_sha"],
                "merge" => &body["sha"],
                "graphql" => &body["variables"]["input"]["expectedHeadOid"],
                _ => panic!("unexpected write"),
            };
            assert_eq!(bound, HEAD);
        }
        http.abort();
        fake_task.abort();
    }
}
