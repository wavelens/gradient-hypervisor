#![allow(dead_code)]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gradient_autoscaler::config::{Connection, GitHubActions, Kubernetes, LauncherConfig};
use gradient_autoscaler::github::GitHubLauncher;
use gradient_autoscaler::github::client::GitHubClient;
use gradient_autoscaler::gradient::GradientClient;
use gradient_autoscaler::kubernetes::KubernetesLauncher;
use gradient_autoscaler::kubernetes::client::KubernetesClient;
use gradient_autoscaler::launcher::Launcher;
use gradient_autoscaler::service::ConnectionService;
use gradient_autoscaler::state::{Launch, State};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::NamedTempFile;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const PUBLIC_URL: &str = "https://scaler.example.com";
pub const WORKFLOW_CONTENTS: &str =
    "/repos/acme/runners/contents/.github/workflows/gradient-worker.yml";

pub fn file(content: &str) -> ResponseTemplate {
    let file = json!({ "content": STANDARD.encode(content), "sha": "abc", "encoding": "base64" });
    ResponseTemplate::new(200).set_body_json(file)
}

pub async fn mount_repository(server: &MockServer, private: bool) {
    let repository = json!({
        "default_branch": "main", "private": private, "owner": { "type": "Organization" }
    });
    Mock::given(method("GET"))
        .and(path("/repos/acme/runners"))
        .respond_with(ResponseTemplate::new(200).set_body_json(repository))
        .mount(server)
        .await;
}

pub fn github_config(svc: &mut Arc<ConnectionService>) -> &mut GitHubActions {
    match &mut Arc::get_mut(svc).unwrap().launcher {
        Launcher::GitHub(github) => &mut github.config,
        Launcher::Kubernetes(_) => panic!("no GitHub launcher"),
    }
}

pub fn registered_worker(worker: Uuid, team: Uuid) -> Value {
    json!({
        "error": false,
        "message": {
            "id": worker,
            "name": "worker",
            "url": "wss://gradient.example.com/proto",
            "peer_id": team,
            "token": "worker-token",
            "nixos_configuration": "{ }",
        },
    })
}

pub async fn swap_with_worker(svc: &ConnectionService, launch: &Launch, worker: Uuid) {
    assert!(svc.state.mark_swapped(launch.id).await.unwrap());
    assert!(
        svc.state
            .set_worker_if_open(launch.id, worker)
            .await
            .unwrap()
    );
}

pub fn github_actions(repository: &str) -> GitHubActions {
    GitHubActions {
        token_file: PathBuf::from("/g"),
        repository: repository.into(),
        allowed_kinds: vec!["ubuntu-latest".into(), "ubuntu-24.04-arm".into()],
        worker_flake: Some("github:wavelens/gradient/v2.1.1#gradient".into()),
        allow_edited_workflow_file: false,
        allow_public_repo: false,
    }
}

pub fn kubernetes() -> Kubernetes {
    serde_json::from_value(json!({
        "namespace": "ci",
        "image": "registry.example.com/gradient-worker:2.1.1",
        "pools": {
            "arm": { "system": "aarch64-linux", "memory": "8Gi" },
            "x86": { "system": "x86_64-linux", "features": ["kvm"], "cpu": "4", "privileged": true },
        },
    }))
    .unwrap()
}

pub fn connection(name: &str, gradient_url: &str, launcher: LauncherConfig) -> Connection {
    Connection {
        name: name.into(),
        gradient_url: Url::parse(gradient_url).unwrap(),
        team: "ops".into(),
        api_key_file: PathBuf::from("/k"),
        projects: None,
        max_launches: 4,
        max_launches_per_kind: 2,
        worker_substituters: vec!["https://cache.example.com".into()],
        worker_trusted_public_keys: vec!["cache.example.com-1:abc=".into()],
        worker_capabilities: Default::default(),
        idle_timeout: 120,
        max_lifetime: 21600,
        launcher,
    }
}

pub async fn github_service(server_uri: &str) -> Arc<ConnectionService> {
    let url = Url::parse(server_uri).unwrap();
    let config = github_actions("acme/runners");
    let client = GitHubClient::with_api_url(url.clone(), "ghp".into(), "acme/runners".into());
    Arc::new(ConnectionService::new(
        connection(
            "ops",
            server_uri,
            LauncherConfig::GitHubActions(config.clone()),
        ),
        Url::parse(PUBLIC_URL).unwrap(),
        GradientClient::new(url, "GRADkey".into()),
        Launcher::GitHub(GitHubLauncher::new(config, client)),
        State::memory().await.unwrap(),
        Arc::default(),
    ))
}

pub struct KubernetesService {
    pub svc: Arc<ConnectionService>,
    _token: NamedTempFile,
}

pub async fn kubernetes_service(server_uri: &str) -> KubernetesService {
    kubernetes_service_with_config(server_uri, kubernetes()).await
}

pub async fn kubernetes_service_with_config(
    server_uri: &str,
    config: Kubernetes,
) -> KubernetesService {
    let url = Url::parse(server_uri).unwrap();
    let mut token = NamedTempFile::new().unwrap();
    writeln!(token, "service-account-token").unwrap();
    let client = KubernetesClient::with_api_url(url.clone(), token.path().to_owned(), "ci");
    let svc = Arc::new(ConnectionService::new(
        connection(
            "ops",
            server_uri,
            LauncherConfig::Kubernetes(config.clone()),
        ),
        Url::parse(PUBLIC_URL).unwrap(),
        GradientClient::new(url, "GRADkey".into()),
        Launcher::Kubernetes(KubernetesLauncher::new(config, client)),
        State::memory().await.unwrap(),
        Arc::default(),
    ));
    KubernetesService { svc, _token: token }
}
