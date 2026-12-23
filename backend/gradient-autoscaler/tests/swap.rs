mod common;

use gradient_autoscaler::config::WorkerCapabilities;
use gradient_autoscaler::github::oidc::{AUDIENCE, OidcVerifier, VerifyError};
use gradient_autoscaler::github::swap::{SwapError, SwapResponse, swap};
use gradient_autoscaler::github::workflow::render;
use gradient_autoscaler::service::ConnectionService;
use gradient_autoscaler::state::{Launch, LaunchState};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PRIVATE_KEY: &str = include_str!("data/oidc-key.pem");
const JWKS: &str = include_str!("data/oidc-jwks.json");
const WORKFLOW_REF: &str = "acme/runners/.github/workflows/gradient-worker.yml@refs/heads/main";
const COMMIT: &str = "c0ffee";

struct Fixture {
    issuer: MockServer,
    gradient: MockServer,
    svc: Arc<ConnectionService>,
    worker: Uuid,
    launch: Launch,
}

async fn fixture() -> Fixture {
    let issuer = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer.uri(),
            "jwks_uri": format!("{}/jwks", issuer.uri()),
        })))
        .mount(&issuer)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(JWKS, "application/json"))
        .mount(&issuer)
        .await;

    let gradient = MockServer::start().await;
    common::mount_repository(&gradient, true).await;
    let svc = common::github_service(&gradient.uri()).await;
    let launch = Launch::new("ops", "4242", "ubuntu-latest");
    svc.state.insert_launch(&launch).await.unwrap();
    Fixture {
        issuer,
        gradient,
        svc,
        worker: Uuid::new_v4(),
        launch,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims(issuer: &str, run_id: &str, exp: u64) -> Value {
    json!({
        "iss": issuer,
        "aud": AUDIENCE,
        "exp": exp,
        "iat": now(),
        "repository": "acme/runners",
        "run_id": run_id,
        "workflow_ref": WORKFLOW_REF,
        "workflow_sha": COMMIT,
    })
}

fn signed(claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".into());
    let key = EncodingKey::from_rsa_pem(PRIVATE_KEY.as_bytes()).unwrap();
    encode(&header, claims, &key).unwrap()
}

impl Fixture {
    fn verifier(&self) -> OidcVerifier {
        OidcVerifier::new(&self.issuer.uri())
    }

    async fn mount_registration(&self) {
        self.mount_workflow(&render(env!("CARGO_PKG_VERSION")))
            .await;
        let body = common::registered_worker(self.worker, Uuid::nil());
        Mock::given(method("POST"))
            .and(path("/api/v1/teams/ops/workers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&self.gradient)
            .await;
    }

    async fn mount_workflow(&self, content: &str) {
        Mock::given(method("GET"))
            .and(path(common::WORKFLOW_CONTENTS))
            .and(query_param("ref", COMMIT))
            .respond_with(common::file(content))
            .mount(&self.gradient)
            .await;
    }

    async fn registrations(&self) -> Vec<wiremock::Request> {
        let mut requests = self.gradient.received_requests().await.unwrap();
        requests.retain(|request| request.method.as_str() == "POST");
        requests
    }

    async fn stored(&self) -> Launch {
        self.svc
            .state
            .launch("ops", self.launch.id)
            .await
            .unwrap()
            .unwrap()
    }

    fn valid_token(&self) -> String {
        signed(&claims(&self.issuer.uri(), "4242", now() + 300))
    }

    async fn swap(&self, token: &str) -> Result<SwapResponse, SwapError> {
        let claims = self.verifier().verify(token, AUDIENCE).await.unwrap();
        swap(&self.svc, &claims, self.launch.id).await
    }
}

#[tokio::test]
async fn valid_token_swaps_once() {
    let mut fixture = fixture().await;
    fixture.mount_registration().await;
    Arc::get_mut(&mut fixture.svc)
        .unwrap()
        .conn
        .worker_capabilities = WorkerCapabilities {
        eval: false,
        secrets: false,
        exec: true,
        ..Default::default()
    };

    let response = fixture.swap(&fixture.valid_token()).await.unwrap();
    assert_eq!(response.token, "worker-token");
    assert_eq!(response.worker_id, fixture.worker);
    assert_eq!(response.team, Uuid::nil());
    assert!(response.server_url.ends_with("/proto") && response.server_url.starts_with("ws://"));
    assert_eq!(fixture.stored().await.worker_id, Some(fixture.worker));

    let body: Value = serde_json::from_slice(&fixture.registrations().await[0].body).unwrap();
    let name = body["display_name"].as_str().unwrap();
    assert!(name.starts_with("gha-4242-") && Uuid::parse_str(&name[9..]).is_ok());
    assert_eq!(body["enable_build"], true);
    assert_eq!(body["enable_network"], true);
    assert_eq!(body["enable_eval"], false);
    assert_eq!(body["enable_secrets"], false);
    assert_eq!(body["enable_exec"], true);

    let replay = fixture.swap(&fixture.valid_token()).await;
    assert!(
        matches!(replay, Err(SwapError::AlreadySwapped)),
        "{replay:?}"
    );
}

#[tokio::test]
async fn failed_registration_lets_the_run_ask_again() {
    let fixture = fixture().await;
    fixture
        .mount_workflow(&render(env!("CARGO_PKG_VERSION")))
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&fixture.gradient)
        .await;
    let failed = fixture.swap(&fixture.valid_token()).await;
    assert!(matches!(failed, Err(SwapError::Failed(_))), "{failed:?}");

    fixture.mount_registration().await;
    fixture.swap(&fixture.valid_token()).await.unwrap();
    assert_eq!(fixture.stored().await.worker_id, Some(fixture.worker));
}

#[tokio::test]
async fn worker_registered_for_a_closed_launch_is_deleted() {
    let fixture = fixture().await;
    fixture
        .mount_workflow(&render(env!("CARGO_PKG_VERSION")))
        .await;
    let body = common::registered_worker(fixture.worker, Uuid::nil());
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_json(body),
        )
        .mount(&fixture.gradient)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!(
            "/api/v1/teams/ops/workers/{}",
            fixture.worker
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "message": "deleted" })))
        .expect(1)
        .mount(&fixture.gradient)
        .await;

    let token = fixture.valid_token();
    let close = async {
        while fixture.registrations().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fixture
            .svc
            .state
            .close_launch(fixture.launch.id, LaunchState::Failed)
            .await
            .unwrap()
    };
    let (result, closed) = tokio::join!(fixture.swap(&token), close);
    assert!(closed);
    assert!(
        matches!(result, Err(SwapError::UnknownLaunch)),
        "{result:?}"
    );
}

#[tokio::test]
async fn wrong_repository_refused() {
    let fixture = fixture().await;
    let mut claims = claims(&fixture.issuer.uri(), "4242", now() + 300);
    claims["repository"] = json!("acme/other");
    let result = fixture.swap(&signed(&claims)).await;
    assert!(
        matches!(result, Err(SwapError::WrongRepository(_))),
        "{result:?}"
    );
    assert!(fixture.registrations().await.is_empty());
}

#[tokio::test]
async fn unknown_run_refused() {
    let fixture = fixture().await;
    let token = signed(&claims(&fixture.issuer.uri(), "9999", now() + 300));
    let result = fixture.swap(&token).await;
    assert!(
        matches!(result, Err(SwapError::UnknownLaunch)),
        "{result:?}"
    );
    assert!(fixture.registrations().await.is_empty());
}

#[tokio::test]
async fn expired_token_refused() {
    let fixture = fixture().await;
    let token = signed(&claims(&fixture.issuer.uri(), "4242", now() - 3600));
    let result = fixture.verifier().verify(&token, AUDIENCE).await;
    assert!(matches!(result, Err(VerifyError::Invalid(_))), "{result:?}");
}

#[tokio::test]
async fn hs256_token_refused() {
    let fixture = fixture().await;
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("test-key".into());
    let claims = claims(&fixture.issuer.uri(), "4242", now() + 300);
    let token = encode(&header, &claims, &EncodingKey::from_secret(JWKS.as_bytes())).unwrap();
    let result = fixture.verifier().verify(&token, AUDIENCE).await;
    assert!(matches!(result, Err(VerifyError::Invalid(_))), "{result:?}");
}

#[tokio::test]
async fn wrong_audience_refused() {
    let fixture = fixture().await;
    let result = fixture
        .verifier()
        .verify(&fixture.valid_token(), "someone-else")
        .await;
    assert!(matches!(result, Err(VerifyError::Invalid(_))), "{result:?}");
}

#[tokio::test]
async fn run_of_another_workflow_or_branch_refused() {
    for workflow_ref in [
        "acme/runners/.github/workflows/other.yml@refs/heads/main",
        "acme/runners/.github/workflows/gradient-worker.yml@refs/heads/feature",
        "acme/other/.github/workflows/gradient-worker.yml@refs/heads/main",
    ] {
        let fixture = fixture().await;
        fixture
            .mount_workflow(&render(env!("CARGO_PKG_VERSION")))
            .await;
        let mut claims = claims(&fixture.issuer.uri(), "4242", now() + 300);
        claims["workflow_ref"] = json!(workflow_ref);
        let result = fixture.swap(&signed(&claims)).await;
        assert!(matches!(result, Err(SwapError::WrongRun)), "{result:?}");
        assert!(fixture.registrations().await.is_empty());
    }
}

#[tokio::test]
async fn run_of_a_changed_workflow_file_refused_unless_allowed() {
    let changed = render(env!("CARGO_PKG_VERSION")).replace("umask 077", "cat");
    for file in [changed.as_str(), "on: workflow_dispatch\n"] {
        let mut fixture = fixture().await;
        fixture.mount_workflow(file).await;
        let result = fixture.swap(&fixture.valid_token()).await;
        assert!(matches!(result, Err(SwapError::WrongRun)), "{result:?}");
        assert!(fixture.registrations().await.is_empty());

        common::github_config(&mut fixture.svc).allow_edited_workflow_file = true;
        fixture.mount_registration().await;
        fixture.swap(&fixture.valid_token()).await.unwrap();
    }
}
