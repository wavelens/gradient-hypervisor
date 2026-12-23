mod common;

use gradient_autoscaler::config::{GitHubActions, WorkerCapabilities};
use gradient_autoscaler::github::workflow::render;
use gradient_autoscaler::scaler::scale;
use gradient_autoscaler::service::ConnectionService;
use gradient_autoscaler::state::{Launch, LaunchState};
use serde_json::{Value, json};
use std::slice::from_ref;
use std::sync::Arc;
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DISPATCHES: &str = "/repos/acme/runners/actions/workflows/gradient-worker.yml/dispatches";

async fn mount_workflow(server: &MockServer, content: &str) {
    Mock::given(method("GET"))
        .and(path(common::WORKFLOW_CONTENTS))
        .and(query_param("ref", "main"))
        .respond_with(common::file(content))
        .mount(server)
        .await;
}

async fn demand(server: &MockServer, builds: Value) {
    Mock::given(method("GET"))
        .and(path("/api/v1/teams/ops/workers/demand"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": false,
            "message": { "builds": builds, "network": 0, "secrets": 0, "eval": 0 }
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn scale_dispatches_and_records_the_launch() {
    let server = MockServer::start().await;
    demand(
        &server,
        json!([{ "architecture": "x86_64-linux", "required_features": [], "build_count": 2 }]),
    )
    .await;
    common::mount_repository(&server, true).await;
    mount_workflow(&server, &render(env!("CARGO_PKG_VERSION"))).await;
    Mock::given(method("POST"))
        .and(path(DISPATCHES))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "workflow_run_id": 77 })))
        .expect(1)
        .mount(&server)
        .await;
    let svc = common::github_service(&server.uri()).await;

    scale(from_ref(&svc)).await.unwrap();

    let launch = svc
        .state
        .launch_by_external_id("ops", "77")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(launch.label, "ubuntu-latest");
    let requests = server.received_requests().await.unwrap();
    let dispatch = requests
        .iter()
        .find(|r| r.url.path().ends_with("/dispatches"))
        .unwrap();
    let body: Value = serde_json::from_slice(&dispatch.body).unwrap();
    assert_eq!(body["ref"], "main");
    assert_eq!(body["inputs"]["launch_id"], launch.id.to_string());
    assert_eq!(body["inputs"]["enable_exec"], "false");
    assert_eq!(body["inputs"]["runs_on"], r#"["ubuntu-latest"]"#);
    assert_eq!(body["inputs"]["substituters"], "https://cache.example.com");
    assert_eq!(
        body["inputs"]["autoscaler_url"],
        "https://scaler.example.com"
    );
}

#[tokio::test]
async fn scale_cancels_queued_run_once_demand_is_gone() {
    let server = MockServer::start().await;
    demand(&server, json!([])).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/runners/actions/runs/55/cancel"))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;
    let svc = common::github_service(&server.uri()).await;
    let launch = Launch {
        state: LaunchState::Queued,
        ..Launch::new("ops", "55", "ubuntu-latest")
    };
    svc.state.insert_launch(&launch).await.unwrap();

    scale(from_ref(&svc)).await.unwrap();

    let stored = svc.state.launch("ops", launch.id).await.unwrap().unwrap();
    assert_eq!(stored.state, LaunchState::Cancelled);
}

#[tokio::test]
async fn scale_does_not_launch_for_only_disabled_roles() {
    for capabilities in [
        WorkerCapabilities {
            eval: false,
            secrets: false,
            ..Default::default()
        },
        WorkerCapabilities {
            eval: false,
            network: false,
            ..Default::default()
        },
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/teams/ops/workers/demand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "message": { "builds": [], "network": 0, "secrets": 1, "eval": 2 }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut svc = common::github_service(&server.uri()).await;
        Arc::get_mut(&mut svc).unwrap().conn.worker_capabilities = capabilities;
        scale(from_ref(&svc)).await.unwrap();
        assert!(svc.state.open_launches("ops").await.unwrap().is_empty());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

async fn launches_with(private: bool, workflow: &str, change: fn(&mut GitHubActions)) -> usize {
    let server = MockServer::start().await;
    demand(
        &server,
        json!([{ "architecture": "x86_64-linux", "required_features": [], "build_count": 2 }]),
    )
    .await;
    common::mount_repository(&server, private).await;
    mount_workflow(&server, workflow).await;
    Mock::given(method("POST"))
        .and(path(DISPATCHES))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "workflow_run_id": 77 })))
        .mount(&server)
        .await;
    let mut svc = common::github_service(&server.uri()).await;
    change(common::github_config(&mut svc));
    let _ = scale(from_ref(&svc)).await;
    svc.state.open_launches("ops").await.unwrap().len()
}

#[tokio::test]
async fn no_run_starts_from_an_edited_workflow_file_unless_allowed() {
    let edited = "on: workflow_dispatch\n";
    assert_eq!(launches_with(true, edited, |_| {}).await, 0);
    let allow = |github: &mut GitHubActions| github.allow_edited_workflow_file = true;
    assert_eq!(launches_with(true, edited, allow).await, 1);
}

#[tokio::test]
async fn no_run_starts_in_a_public_repository_unless_allowed() {
    let workflow = render(env!("CARGO_PKG_VERSION"));
    assert_eq!(launches_with(false, &workflow, |_| {}).await, 0);
    let allow = |github: &mut GitHubActions| github.allow_public_repo = true;
    assert_eq!(launches_with(false, &workflow, allow).await, 1);
}

async fn github_service_with_launch(server: &MockServer) -> (Arc<ConnectionService>, Launch) {
    common::mount_repository(server, true).await;
    mount_workflow(server, &render(env!("CARGO_PKG_VERSION"))).await;
    Mock::given(method("POST"))
        .and(path(DISPATCHES))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "workflow_run_id": 77 })))
        .mount(server)
        .await;
    let svc = common::github_service(&server.uri()).await;
    let launch = Launch::new("ops", "55", "ubuntu-latest");
    svc.state.insert_launch(&launch).await.unwrap();
    (svc, launch)
}

#[tokio::test]
async fn failed_demand_read_cancels_nothing() {
    let server = MockServer::start().await;
    let (svc, launch) = github_service_with_launch(&server).await;

    scale(from_ref(&svc)).await.unwrap();

    let stored = svc.state.launch("ops", launch.id).await.unwrap().unwrap();
    assert_eq!(stored.state, LaunchState::Dispatched);
}

#[tokio::test]
async fn draining_worker_is_replaced() {
    for (draining, launches) in [(false, 1), (true, 2)] {
        let server = MockServer::start().await;
        demand(
            &server,
            json!([{ "architecture": "x86_64-linux", "required_features": [], "build_count": 2 }]),
        )
        .await;
        let (svc, launch) = github_service_with_launch(&server).await;
        let worker = Uuid::new_v4();
        common::swap_with_worker(&svc, &launch, worker).await;
        let connected = LaunchState::Connected;
        svc.state
            .advance_launch(launch.id, connected)
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/api/v1/teams/ops/workers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "message": [{ "worker_id": worker, "live": {
                    "architectures": ["x86_64-linux"], "system_features": [],
                    "max_concurrent_builds": 4, "draining": draining
                } }]
            })))
            .mount(&server)
            .await;

        scale(from_ref(&svc)).await.unwrap();

        assert_eq!(
            svc.state.open_launches("ops").await.unwrap().len(),
            launches
        );
    }
}
