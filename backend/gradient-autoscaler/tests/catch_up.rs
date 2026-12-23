mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{PUBLIC_URL, WORKFLOW_CONTENTS};
use gradient_autoscaler::catch_up::catch_up;
use gradient_autoscaler::events::record_connected_workers;
use gradient_autoscaler::github::workflow::render;
use gradient_autoscaler::service::ConnectionService;
use gradient_autoscaler::setup::setup;
use gradient_autoscaler::state::{Launch, LaunchState, SecretKind};
use serde_json::{Value, json};
use std::slice::from_ref;
use std::sync::Arc;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn service(server: &MockServer) -> Arc<ConnectionService> {
    common::github_service(&server.uri()).await
}

async fn mount(
    server: &MockServer,
    verb: &str,
    route: &str,
    response: ResponseTemplate,
    expected: Option<u64>,
) {
    let mock = Mock::given(method(verb))
        .and(path(route))
        .respond_with(response);
    match expected {
        Some(times) => mock.expect(times).mount(server).await,
        None => mock.mount(server).await,
    }
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn envelope(message: Value) -> ResponseTemplate {
    ok(json!({ "error": false, "message": message }))
}

async fn repository_and_runners(server: &MockServer) {
    let repo = json!({ "default_branch": "main", "private": true, "owner": { "type": "User" } });
    mount(server, "GET", "/repos/acme/runners", ok(repo), None).await;
    mount(
        server,
        "GET",
        "/repos/acme/runners/actions/runners",
        ok(json!({ "runners": [] })),
        None,
    )
    .await;
}

async fn body_of(server: &MockServer, verb: &str, route: &str) -> Value {
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|r| r.method.as_str() == verb && r.url.path() == route)
        .unwrap();
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn setup_creates_hooks_and_workflow() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/webhooks",
        envelope(json!([])),
        None,
    )
    .await;
    let created = envelope(json!({ "webhook": {}, "secret": "gradient-secret" }));
    mount(
        &server,
        "POST",
        "/api/v1/teams/ops/webhooks",
        created,
        Some(1),
    )
    .await;
    mount(
        &server,
        "GET",
        "/repos/acme/runners/hooks",
        ok(json!([])),
        None,
    )
    .await;
    mount(
        &server,
        "POST",
        "/repos/acme/runners/hooks",
        ok(json!({ "id": 1 })),
        Some(1),
    )
    .await;
    mount(
        &server,
        "GET",
        WORKFLOW_CONTENTS,
        ResponseTemplate::new(404),
        None,
    )
    .await;
    mount(&server, "PUT", WORKFLOW_CONTENTS, ok(json!({})), Some(1)).await;
    repository_and_runners(&server).await;
    let svc = service(&server).await;

    setup(&svc).await;

    let gradient_hook = body_of(&server, "POST", "/api/v1/teams/ops/webhooks").await;
    assert_eq!(gradient_hook["url"], format!("{PUBLIC_URL}/c/ops/gradient"));
    assert_eq!(gradient_hook["events"], json!(["worker.demand"]));
    assert_eq!(gradient_hook["name"], "gradient-autoscaler-ops");
    let stored = svc
        .state
        .secret("ops", SecretKind::GradientHook)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("gradient-secret"));

    let github_hook = body_of(&server, "POST", "/repos/acme/runners/hooks").await;
    assert_eq!(
        github_hook["config"]["url"],
        format!("{PUBLIC_URL}/c/ops/github")
    );
    let stored = svc
        .state
        .secret("ops", SecretKind::GitHubHook)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(github_hook["config"]["secret"], stored);

    let workflow = body_of(&server, "PUT", WORKFLOW_CONTENTS).await;
    assert!(workflow.get("sha").is_none());
    let content = STANDARD
        .decode(workflow["content"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        String::from_utf8(content).unwrap(),
        render(env!("CARGO_PKG_VERSION"))
    );
}

#[tokio::test]
async fn setup_rotates_lost_gradient_secret() {
    let server = MockServer::start().await;
    let hook_id = Uuid::new_v4();
    let existing = json!([{
        "id": hook_id, "name": "gradient-autoscaler",
        "url": format!("{PUBLIC_URL}/c/ops/gradient"), "events": ["worker.demand"], "active": true
    }]);
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/webhooks",
        envelope(existing),
        None,
    )
    .await;
    mount(
        &server,
        "POST",
        "/api/v1/teams/ops/webhooks",
        ok(json!({})),
        Some(0),
    )
    .await;
    let rotate = format!("/api/v1/teams/ops/webhooks/{hook_id}/rotate-secret");
    mount(
        &server,
        "POST",
        &rotate,
        envelope(json!({ "secret": "rotated" })),
        Some(1),
    )
    .await;
    let svc = service(&server).await;

    setup(&svc).await;

    let stored = svc
        .state
        .secret("ops", SecretKind::GradientHook)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("rotated"));
}

#[tokio::test]
async fn setup_repairs_disabled_webhooks_and_keeps_their_secrets() {
    let server = MockServer::start().await;
    let hook_id = Uuid::new_v4();
    let gradient_url = format!("{PUBLIC_URL}/c/ops/gradient");
    let github_url = format!("{PUBLIC_URL}/c/ops/github");
    let team_hooks = "/api/v1/teams/ops/webhooks";
    let team_hook = format!("{team_hooks}/{hook_id}");
    let disabled = json!([{
        "id": hook_id, "name": "gradient-autoscaler", "url": gradient_url,
        "events": ["worker.demand"], "active": false
    }]);
    let without_job_events = json!([{
        "id": 7, "active": true, "events": ["workflow_run"],
        "config": { "url": github_url, "content_type": "json" }
    }]);
    mount(&server, "GET", team_hooks, envelope(disabled), None).await;
    mount(&server, "PATCH", &team_hook, envelope(json!({})), Some(1)).await;
    let github_hooks = "/repos/acme/runners/hooks";
    mount(&server, "GET", github_hooks, ok(without_job_events), None).await;
    let github_hook = format!("{github_hooks}/7");
    mount(&server, "PATCH", &github_hook, ok(json!({})), Some(1)).await;
    let svc = service(&server).await;
    for (kind, secret) in [
        (SecretKind::GradientHook, "team-secret"),
        (SecretKind::GitHubHook, "repository-secret"),
    ] {
        svc.state.put_secret("ops", kind, secret).await.unwrap();
    }

    setup(&svc).await;

    let repaired = body_of(&server, "PATCH", &team_hook).await;
    assert_eq!(repaired["active"], true);
    assert_eq!(repaired["events"], json!(["worker.demand"]));
    let repaired = body_of(&server, "PATCH", &github_hook).await;
    assert_eq!(repaired["events"], json!(["workflow_run", "workflow_job"]));
    assert_eq!(repaired["config"]["secret"], "repository-secret");
    let stored = svc.state.secret("ops", SecretKind::GradientHook).await;
    assert_eq!(stored.unwrap().as_deref(), Some("team-secret"));
}

#[tokio::test]
async fn setup_moves_the_webhook_of_the_connection_to_a_new_url() {
    let server = MockServer::start().await;
    let hook_id = Uuid::new_v4();
    let team_hooks = "/api/v1/teams/ops/webhooks";
    let team_hook = format!("{team_hooks}/{hook_id}");
    let old_url = json!([{
        "id": hook_id, "name": "gradient-autoscaler-ops", "url": "https://old.example.com/c/ops/gradient",
        "events": ["worker.demand"], "active": true
    }]);
    mount(&server, "GET", team_hooks, envelope(old_url), None).await;
    mount(&server, "POST", team_hooks, ok(json!({})), Some(0)).await;
    mount(&server, "PATCH", &team_hook, envelope(json!({})), Some(1)).await;
    let rotated = envelope(json!({ "secret": "rotated" }));
    let rotate = format!("{team_hook}/rotate-secret");
    mount(&server, "POST", &rotate, rotated, Some(1)).await;
    let svc = service(&server).await;
    svc.state
        .put_secret("ops", SecretKind::GradientHook, "known-to-the-old-url")
        .await
        .unwrap();

    setup(&svc).await;

    let moved = body_of(&server, "PATCH", &team_hook).await;
    assert_eq!(moved["url"], format!("{PUBLIC_URL}/c/ops/gradient"));
    let stored = svc.state.secret("ops", SecretKind::GradientHook).await;
    assert_eq!(stored.unwrap().as_deref(), Some("rotated"));
}

#[tokio::test]
async fn setup_leaves_user_owned_workflow_alone() {
    let server = MockServer::start().await;
    let edited = "name: my worker\non: workflow_dispatch\n";
    let file = json!({ "content": STANDARD.encode(edited), "sha": "abc", "encoding": "base64" });
    mount(&server, "GET", WORKFLOW_CONTENTS, ok(file), None).await;
    mount(&server, "PUT", WORKFLOW_CONTENTS, ok(json!({})), Some(0)).await;
    let svc = service(&server).await;

    setup(&svc).await;
}

#[tokio::test]
async fn catch_up_closes_launch_missed_by_webhook() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/workers/demand",
        envelope(json!({ "builds": [], "network": 0, "secrets": 0, "eval": 0 })),
        None,
    )
    .await;
    let svc = service(&server).await;
    let never_connected = Launch::new("ops", "31", "ubuntu-latest");
    let finished = Launch::new("ops", "32", "ubuntu-latest");
    let still_queued = Launch::new("ops", "33", "ubuntu-latest");
    let swapped_but_offline = Launch::new("ops", "34", "ubuntu-latest");
    for launch in [
        &never_connected,
        &finished,
        &still_queued,
        &swapped_but_offline,
    ] {
        svc.state.insert_launch(launch).await.unwrap();
    }
    let worker = Uuid::new_v4();
    let offline_worker = Uuid::new_v4();
    common::swap_with_worker(&svc, &finished, worker).await;
    common::swap_with_worker(&svc, &swapped_but_offline, offline_worker).await;
    let team_workers = json!([
        { "worker_id": worker, "display_name": "gha-32-1", "connected": true, "live": {
            "architectures": ["x86_64-linux"], "system_features": ["kvm"],
            "max_concurrent_builds": 4, "ram_total_mb": 16000
        } },
        { "worker_id": offline_worker, "display_name": "gha-34-1", "connected": false, "live": null }
    ]);
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/workers",
        envelope(team_workers),
        None,
    )
    .await;
    let offline_delete = format!("/api/v1/teams/ops/workers/{offline_worker}");
    mount(
        &server,
        "DELETE",
        &offline_delete,
        envelope(json!("deleted")),
        Some(1),
    )
    .await;
    for (run_id, status) in [
        (31, "completed"),
        (32, "completed"),
        (33, "queued"),
        (34, "completed"),
    ] {
        let run = ok(json!({ "id": run_id, "status": status, "conclusion": null }));
        mount(
            &server,
            "GET",
            &format!("/repos/acme/runners/actions/runs/{run_id}"),
            run,
            None,
        )
        .await;
    }
    let delete = format!("/api/v1/teams/ops/workers/{worker}");
    mount(
        &server,
        "DELETE",
        &delete,
        envelope(json!("deleted")),
        Some(1),
    )
    .await;
    mount(
        &server,
        "POST",
        "/repos/acme/runners/actions/runs/33/cancel",
        ResponseTemplate::new(202),
        None,
    )
    .await;

    catch_up(from_ref(&svc)).await;

    let state = |id| {
        let svc = &svc;
        async move { svc.state.launch("ops", id).await.unwrap().unwrap().state }
    };
    assert_eq!(state(never_connected.id).await, LaunchState::Failed);
    assert_eq!(state(finished.id).await, LaunchState::Completed);
    assert_eq!(state(still_queued.id).await, LaunchState::Cancelled);
    assert_eq!(state(swapped_but_offline.id).await, LaunchState::Failed);
    let learned = svc
        .state
        .profile("ops", "ubuntu-latest")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(learned.features, ["kvm"]);
}

async fn state_after_worker_reports(architectures: Value, build: bool) -> (LaunchState, bool) {
    let server = MockServer::start().await;
    let mut svc = service(&server).await;
    Arc::get_mut(&mut svc)
        .unwrap()
        .conn
        .worker_capabilities
        .build = build;
    let launch = Launch::new("ops", "41", "ubuntu-latest");
    svc.state.insert_launch(&launch).await.unwrap();
    let worker = Uuid::new_v4();
    common::swap_with_worker(&svc, &launch, worker).await;
    let workers = json!([{ "worker_id": worker, "live": {
        "architectures": architectures, "system_features": [], "max_concurrent_builds": 1
    } }]);
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/workers",
        envelope(workers),
        None,
    )
    .await;

    record_connected_workers(&svc).await.unwrap();

    let stored = svc.state.launch("ops", launch.id).await.unwrap().unwrap();
    let learned = svc.state.profile("ops", "ubuntu-latest").await.unwrap();
    (stored.state, learned.is_some())
}

#[tokio::test]
async fn worker_is_learned_only_after_it_reported_its_systems() {
    assert_eq!(
        state_after_worker_reports(json!([]), true).await,
        (LaunchState::Dispatched, false)
    );
    assert_eq!(
        state_after_worker_reports(json!(["x86_64-linux"]), true).await,
        (LaunchState::Connected, true)
    );
}

#[tokio::test]
async fn worker_that_cannot_build_connects_without_a_profile() {
    assert_eq!(
        state_after_worker_reports(json!([]), false).await,
        (LaunchState::Connected, false)
    );
}

async fn labels_after_setup(svc: &ConnectionService) -> Vec<String> {
    setup(svc).await;
    let kinds = svc.kinds().await.unwrap();
    kinds.into_iter().map(|kind| kind.label).collect()
}

#[tokio::test]
async fn failed_runner_listings_keep_the_known_runners() {
    let server = MockServer::start().await;
    let repo =
        json!({ "default_branch": "main", "private": true, "owner": { "type": "Organization" } });
    mount(&server, "GET", "/repos/acme/runners", ok(repo), None).await;
    let custom = |name: &str| json!([{ "name": name, "type": "custom" }]);
    let self_hosted = json!({ "runners": [
        { "name": "one", "status": "online", "labels": custom("rack-1") },
        { "name": "two", "status": "offline", "labels": custom("rack-2") },
    ] });
    let larger = json!({ "runners": [{
        "name": "big", "platform": "linux-x64",
        "machine_size_details": { "cpu_cores": 16, "memory_gb": 64 }
    }] });
    for (route, listing) in [
        ("/repos/acme/runners/actions/runners", self_hosted),
        ("/orgs/acme/actions/hosted-runners", larger),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ok(listing))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let svc = service(&server).await;

    let known = labels_after_setup(&svc).await;
    assert!(known.contains(&"big".to_owned()), "{known:?}");
    assert!(known.contains(&"rack-1".to_owned()), "{known:?}");
    assert!(!known.contains(&"rack-2".to_owned()), "{known:?}");
    assert_eq!(labels_after_setup(&svc).await, known);
}

#[tokio::test]
async fn setup_deletes_workers_left_over_from_ended_launches() {
    let server = MockServer::start().await;
    let svc = service(&server).await;
    let ended = Launch::new("ops", "51", "ubuntu-latest");
    let open = Launch::new("ops", "52", "ubuntu-latest");
    for launch in [&ended, &open] {
        svc.state.insert_launch(launch).await.unwrap();
    }
    svc.state
        .close_launch(ended.id, LaunchState::Failed)
        .await
        .unwrap();
    let mut workers = Vec::new();
    for (display_name, deletions) in [
        (format!("gha-51-{}", ended.id), 1),
        (format!("gha-52-{}", open.id), 0),
        (format!("rack-{}", Uuid::new_v4()), 0),
        (
            "ä-worker-of-an-admin-with-a-long-name-0123456789".to_owned(),
            0,
        ),
    ] {
        let id = Uuid::new_v4();
        workers.push(json!({ "worker_id": id, "display_name": display_name, "live": null }));
        let worker = format!("/api/v1/teams/ops/workers/{id}");
        let deleted = envelope(json!("deleted"));
        mount(&server, "DELETE", &worker, deleted, Some(deletions)).await;
    }
    let team_workers = envelope(json!(workers));
    mount(
        &server,
        "GET",
        "/api/v1/teams/ops/workers",
        team_workers,
        None,
    )
    .await;

    setup(&svc).await;
}
