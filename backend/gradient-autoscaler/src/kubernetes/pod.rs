use crate::config::pod_options::{PEERS_DIR, PEERS_VOLUME, STATE_DIR, STATE_VOLUME};
use crate::config::{Connection, Kubernetes, Pool};
use crate::kubernetes::client::Pod;
use crate::launcher::Progress;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub const CONNECTION_LABEL: &str = "gradient.wavelens.io/connection";
pub const LAUNCH_LABEL: &str = "gradient.wavelens.io/launch";
pub const POOL_LABEL: &str = "gradient.wavelens.io/pool";
const IMAGE_PULL_FAILURE_TIMEOUT: Duration = Duration::minutes(2);
const IMAGE_PULL_FAILURES: [&str; 2] = ["ErrImagePull", "ImagePullBackOff"];
const START_FAILURES: [&str; 3] = [
    "InvalidImageName",
    "CreateContainerConfigError",
    "CreateContainerError",
];

pub struct WorkerPod<'a> {
    pub connection: &'a Connection,
    pub launch_id: Uuid,
    pub pool_name: &'a str,
    pub pool: &'a Pool,
    pub cluster: &'a Kubernetes,
    pub server_url: &'a str,
    pub worker_id: Uuid,
}

pub fn pod_name(launch_id: Uuid) -> String {
    format!("gradient-worker-{launch_id}")
}

impl WorkerPod<'_> {
    pub fn manifest(&self) -> Value {
        let name = pod_name(self.launch_id);
        let mut manifest = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name,
                "labels": {
                    "app.kubernetes.io/name": "gradient-worker",
                    "app.kubernetes.io/managed-by": "gradient-autoscaler",
                    CONNECTION_LABEL: self.connection.name,
                    LAUNCH_LABEL: self.launch_id.to_string(),
                    POOL_LABEL: self.pool_name,
                },
            },
            "spec": {
                "restartPolicy": "Never",
                "automountServiceAccountToken": false,
                "enableServiceLinks": false,
                "hostUsers": self.pool.host_users,
                "activeDeadlineSeconds": self.connection.max_lifetime + self.cluster.finish_builds_seconds,
                "nodeSelector": self.required_node_labels(),
                "tolerations": self.pool.tolerations,
                "imagePullSecrets": self.cluster.image_pull_secrets.iter()
                    .map(|secret| json!({ "name": secret }))
                    .collect::<Vec<_>>(),
                "containers": [{
                    "name": "worker",
                    "image": self.cluster.image,
                    "env": self.env(),
                    "resources": self.resources(),
                    "securityContext": { "privileged": self.pool.privileged },
                    "volumeMounts": [
                        { "name": PEERS_VOLUME, "mountPath": PEERS_DIR, "readOnly": true },
                        { "name": STATE_VOLUME, "mountPath": STATE_DIR },
                    ],
                }],
                "volumes": [
                    { "name": PEERS_VOLUME, "secret": { "secretName": name, "defaultMode": 0o400 } },
                    { "name": STATE_VOLUME, "emptyDir": { "sizeLimit": self.pool.ephemeral_storage } },
                ],
            },
        });
        let options = &self.pool.pod_options;
        manifest["spec"]["volumes"]
            .as_array_mut()
            .unwrap()
            .extend(options.volumes.iter().map(|volume| json!(volume)));
        manifest["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .unwrap()
            .extend(options.volume_mounts.iter().map(|mount| json!(mount)));
        manifest
    }

    fn env(&self) -> Vec<Value> {
        let capabilities = &self.connection.worker_capabilities;
        let mut env = vec![
            ("GRADIENT_WORKER_SERVER_URL", self.server_url.to_owned()),
            ("GRADIENT_WORKER_ID", self.worker_id.to_string()),
            ("GRADIENT_WORKER_PEERS_FILE", format!("{PEERS_DIR}/peers")),
            ("GRADIENT_WORKER_BASE_DIR", STATE_DIR.to_owned()),
            (
                "GRADIENT_WORKER_CAPABILITIES_BUILD",
                capabilities.build.to_string(),
            ),
            (
                "GRADIENT_WORKER_CAPABILITIES_NETWORK",
                capabilities.network.to_string(),
            ),
            (
                "GRADIENT_WORKER_CAPABILITIES_SECRETS",
                capabilities.secrets.to_string(),
            ),
            (
                "GRADIENT_WORKER_CAPABILITIES_EXEC",
                capabilities.exec.to_string(),
            ),
            (
                "GRADIENT_WORKER_CAPABILITIES_EVAL",
                capabilities.eval.to_string(),
            ),
            (
                "GRADIENT_WORKER_BUILD_MAX_CONCURRENT",
                self.pool.max_jobs.to_string(),
            ),
            (
                "GRADIENT_WORKER_IDLE_TIMEOUT",
                self.connection.idle_timeout.to_string(),
            ),
            (
                "GRADIENT_WORKER_MAX_LIFETIME",
                self.connection.max_lifetime.to_string(),
            ),
            (
                "GRADIENT_WORKER_SYSTEM_ARCHITECTURES",
                self.pool.system.clone(),
            ),
            ("NIX_CONFIG", self.build_nix_config()),
        ];
        if !self.pool.features.is_empty() {
            env.push((
                "GRADIENT_WORKER_SYSTEM_FEATURES",
                self.pool.features.join(","),
            ));
        }

        let mut env: Vec<Value> = env
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        env.extend(self.pool.pod_options.env.iter().map(|var| json!(var)));
        env
    }

    fn build_nix_config(&self) -> String {
        format!(
            "sandbox-fallback = {}\nsystem-features = {}\nextra-substituters = {}\nextra-trusted-public-keys = {}",
            self.pool.sandbox_fallback,
            self.pool.features.join(" "),
            self.connection.worker_substituters.join(" "),
            self.connection.worker_trusted_public_keys.join(" "),
        )
    }

    fn required_node_labels(&self) -> BTreeMap<&str, &str> {
        let architecture = match self.pool.system.as_str() {
            "x86_64-linux" => Some("amd64"),
            "aarch64-linux" => Some("arm64"),
            _ => None,
        };
        let configured = self.pool.node_selector.iter();
        architecture
            .map(|value| ("kubernetes.io/arch", value))
            .into_iter()
            .chain(configured.map(|(name, value)| (name.as_str(), value.as_str())))
            .collect()
    }

    fn resources(&self) -> Value {
        let disk = json!(self.pool.ephemeral_storage);
        let mut requests = Map::from_iter([("ephemeral-storage".to_owned(), disk)]);
        let mut limits = requests.clone();
        if let Some(cpu) = &self.pool.cpu {
            requests.insert("cpu".into(), json!(cpu));
        }

        if let Some(memory) = &self.pool.memory {
            requests.insert("memory".into(), json!(memory));
            limits.insert("memory".into(), json!(memory));
        }

        for (name, quantity) in &self.pool.extended_resource_requests {
            requests.insert(name.clone(), json!(quantity));
            limits.insert(name.clone(), json!(quantity));
        }

        json!({ "requests": requests, "limits": limits })
    }
}

pub fn peers_secret(pod: &Pod, team: Uuid, token: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": pod.metadata.name,
            "labels": pod.metadata.labels,
            "ownerReferences": [{
                "apiVersion": "v1",
                "kind": "Pod",
                "name": pod.metadata.name,
                "uid": pod.metadata.uid,
            }],
        },
        "type": "Opaque",
        "stringData": { "peers": format!("{team}:{token}\n") },
    })
}

pub fn progress_of(pod: Option<&Pod>, now: OffsetDateTime) -> Progress {
    let Some(pod) = pod.filter(|pod| pod.metadata.deletion_timestamp.is_none()) else {
        return Progress::Ended;
    };
    let Some(status) = &pod.status else {
        return Progress::Waiting;
    };

    let pull_failures_count = status
        .start_time
        .is_some_and(|start| now - start > IMAGE_PULL_FAILURE_TIMEOUT);
    let failed_to_start = status
        .container_statuses
        .iter()
        .filter_map(|container| {
            container
                .state
                .as_ref()?
                .waiting
                .as_ref()?
                .reason
                .as_deref()
        })
        .any(|reason| {
            START_FAILURES.contains(&reason)
                || (pull_failures_count && IMAGE_PULL_FAILURES.contains(&reason))
        });
    match status.phase.as_deref() {
        _ if failed_to_start => Progress::Ended,
        Some("Succeeded" | "Failed") => Progress::Ended,
        Some("Running" | "Unknown") => Progress::Running,
        _ => Progress::Waiting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        serde_json::from_value(json!({
            "name": "ops",
            "gradientUrl": "https://gradient.example.com",
            "team": "ops",
            "apiKeyFile": "/k",
            "workerSubstituters": ["https://cache.example.com"],
            "maxLifetime": 3600,
            "kubernetes": cluster_fields(),
        }))
        .unwrap()
    }

    fn cluster_fields() -> Value {
        json!({
            "namespace": "ci",
            "image": "registry.example.com/gradient-worker:2.1.1",
            "imagePullSecrets": ["registry"],
            "pools": { "x86": { "system": "x86_64-linux" } },
        })
    }

    fn cluster() -> Kubernetes {
        serde_json::from_value(cluster_fields()).unwrap()
    }

    fn pool() -> Pool {
        serde_json::from_value(pool_fields()).unwrap()
    }

    fn pool_fields() -> Value {
        json!({
            "system": "x86_64-linux",
            "features": ["kvm"],
            "cpu": "4",
            "memory": "16Gi",
            "nodeSelector": { "builders": "true" },
            "tolerations": [{ "key": "builders", "operator": "Exists" }],
            "privileged": true,
        })
    }

    fn pool_with(options: Value) -> Pool {
        let mut fields = pool_fields();
        fields
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        serde_json::from_value(fields).unwrap()
    }

    fn manifest_of(pool: &Pool) -> Value {
        WorkerPod {
            connection: &connection(),
            launch_id: Uuid::nil(),
            pool_name: "x86",
            pool,
            cluster: &cluster(),
            server_url: "wss://gradient.example.com/proto",
            worker_id: Uuid::from_u128(7),
        }
        .manifest()
    }

    fn env_of(manifest: &Value) -> BTreeMap<String, String> {
        manifest["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|var| {
                let name = var["name"].as_str().unwrap().to_owned();
                (name, var["value"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn pod_with(phase: &str, waiting: Option<&str>) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": "p" },
            "status": {
                "phase": phase,
                "containerStatuses": [{ "state": match waiting {
                    Some(reason) => json!({ "waiting": { "reason": reason } }),
                    None => json!({ "running": {} }),
                } }],
            },
        }))
        .unwrap()
    }

    #[test]
    fn pod_runs_once_on_the_pool_and_reads_its_token_from_the_secret() {
        let pool = pool();
        let manifest = manifest_of(&pool);
        let spec = &manifest["spec"];
        let container = &spec["containers"][0];
        let env = env_of(&manifest);

        assert_eq!(spec["restartPolicy"], "Never");
        assert_eq!(spec["automountServiceAccountToken"], false);
        assert_eq!(
            spec["nodeSelector"],
            json!({ "builders": "true", "kubernetes.io/arch": "amd64" })
        );
        assert_eq!(spec["tolerations"][0]["key"], "builders");
        assert_eq!(spec["imagePullSecrets"], json!([{ "name": "registry" }]));
        assert_eq!(container["securityContext"]["privileged"], true);
        assert_eq!(
            container["resources"]["requests"],
            json!({ "cpu": "4", "memory": "16Gi", "ephemeral-storage": "50Gi" })
        );
        assert_eq!(
            container["resources"]["limits"],
            json!({ "memory": "16Gi", "ephemeral-storage": "50Gi" })
        );
        assert_eq!(
            spec["volumes"][0]["secret"]["secretName"],
            manifest["metadata"]["name"]
        );
        assert_eq!(env["GRADIENT_WORKER_ID"], Uuid::from_u128(7).to_string());
        assert_eq!(env["GRADIENT_WORKER_CAPABILITIES_EXEC"], "false");
        assert_eq!(
            env["GRADIENT_WORKER_PEERS_FILE"],
            "/run/secrets/gradient/peers"
        );
        assert!(env["NIX_CONFIG"].contains("extra-substituters = https://cache.example.com"));
        assert_eq!(manifest["metadata"]["labels"][CONNECTION_LABEL], "ops");
    }

    #[test]
    fn secret_holds_the_peer_line_and_is_owned_by_the_pod() {
        let pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "gradient-worker-1", "uid": "abc", "labels": { CONNECTION_LABEL: "ops" } },
        }))
        .unwrap();
        let team = Uuid::from_u128(3);
        let secret = peers_secret(&pod, team, "tok");

        assert_eq!(secret["stringData"]["peers"], format!("{team}:tok\n"));
        assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "abc");
        assert_eq!(secret["metadata"]["labels"][CONNECTION_LABEL], "ops");
    }

    #[test]
    fn progress_follows_the_pod_phase() {
        let cases = [
            (
                Some(pod_with("Pending", Some("ContainerCreating"))),
                Progress::Waiting,
            ),
            (
                Some(pod_with("Pending", Some("InvalidImageName"))),
                Progress::Ended,
            ),
            (Some(pod_with("Running", None)), Progress::Running),
            (Some(pod_with("Succeeded", None)), Progress::Ended),
            (Some(pod_with("Failed", None)), Progress::Ended),
            (None, Progress::Ended),
        ];
        for (pod, expected) in cases {
            assert_eq!(
                progress_of(pod.as_ref(), OffsetDateTime::now_utc()),
                expected,
                "{pod:?}"
            );
        }
    }

    #[test]
    fn pod_options_append_to_generated_volumes_mounts_and_environment() {
        let mut pool = pool();
        let baseline = manifest_of(&pool);
        pool.pod_options = serde_json::from_value(json!({
            "volumes": [
                {"name": "fetch-auth", "secret": {"secretName": "tenant-fetch-auth"}},
                {"name": "scratch"}
            ],
            "volumeMounts": [{"name": "fetch-auth", "mountPath": "/creds", "readOnly": true}],
            "env": [
                {"name": "FETCH_MODE", "valueFrom": {"configMapKeyRef": {"name": "worker-config", "key": "mode"}}},
                {"name": "NODE_NAME", "value": "", "valueFrom": {"fieldRef": {"fieldPath": "spec.nodeName"}}}
            ]
        })).unwrap();
        pool.pod_options.validate().unwrap();
        let manifest = manifest_of(&pool);
        for (path, expected) in [
            (
                "/spec/volumes",
                json!([
                    {"name": "fetch-auth", "secret": {"secretName": "tenant-fetch-auth"}},
                    {"name": "scratch"}
                ]),
            ),
            (
                "/spec/containers/0/volumeMounts",
                json!([{"name": "fetch-auth", "mountPath": "/creds", "readOnly": true}]),
            ),
            (
                "/spec/containers/0/env",
                json!([
                    {"name": "FETCH_MODE", "valueFrom": {"configMapKeyRef": {"name": "worker-config", "key": "mode"}}},
                    {"name": "NODE_NAME", "value": "", "valueFrom": {"fieldRef": {"fieldPath": "spec.nodeName"}}}
                ]),
            ),
        ] {
            let original = baseline.pointer(path).unwrap().as_array().unwrap();
            let extended = manifest.pointer(path).unwrap().as_array().unwrap();
            assert!(extended.starts_with(original), "{path}");
            assert_eq!(
                &extended[original.len()..],
                expected.as_array().unwrap(),
                "{path}"
            );
        }
    }

    #[test]
    fn all_generated_environment_fields_are_protected_by_config_validation() {
        let pool = pool();
        let manifest = manifest_of(&pool);
        for env in manifest["spec"]["containers"][0]["env"].as_array().unwrap() {
            let options: crate::config::pod_options::PodOptions =
                serde_json::from_value(json!({"env": [env]})).unwrap();
            assert!(
                options.validate().is_err(),
                "unprotected generated environment: {env}"
            );
        }
    }

    #[test]
    fn pod_enforces_the_pool_build_slots() {
        let mut pool = pool();
        pool.max_jobs = 2;
        let manifest = manifest_of(&pool);
        assert_eq!(
            env_of(&manifest)["GRADIENT_WORKER_BUILD_MAX_CONCURRENT"],
            "2"
        );
    }

    #[test]
    fn worker_and_nix_get_the_system_and_features_of_the_pool() {
        let mut pool = pool();
        pool.features = vec!["cuda".into(), "kvm".into()];
        let env = env_of(&manifest_of(&pool));

        assert_eq!(env["GRADIENT_WORKER_SYSTEM_ARCHITECTURES"], "x86_64-linux");
        assert_eq!(env["GRADIENT_WORKER_SYSTEM_FEATURES"], "cuda,kvm");
        assert!(env["NIX_CONFIG"].contains("system-features = cuda kvm"));
    }

    #[test]
    fn node_selector_of_the_pool_wins_over_the_default_architecture() {
        let mut pool = pool();
        pool.node_selector = BTreeMap::from([("kubernetes.io/arch".into(), "custom".into())]);
        let manifest = manifest_of(&pool);
        assert_eq!(
            manifest["spec"]["nodeSelector"],
            json!({ "kubernetes.io/arch": "custom" })
        );
    }

    #[test]
    fn pod_requests_the_extended_resources_of_the_pool() {
        let mut pool = pool();
        pool.extended_resource_requests =
            BTreeMap::from([("devices.kubevirt.io/kvm".into(), "1".into())]);
        let resources = manifest_of(&pool)["spec"]["containers"][0]["resources"].take();
        assert_eq!(resources["requests"]["devices.kubevirt.io/kvm"], "1");
        assert_eq!(resources["limits"]["devices.kubevirt.io/kvm"], "1");
    }

    #[test]
    fn disk_of_the_pod_is_limited() {
        for (pool, expected) in [
            (pool(), "50Gi"),
            (pool_with(json!({ "ephemeralStorage": "200Gi" })), "200Gi"),
        ] {
            let manifest = manifest_of(&pool);
            let resources = &manifest["spec"]["containers"][0]["resources"];
            assert_eq!(resources["limits"]["ephemeral-storage"], expected);
            assert_eq!(
                manifest["spec"]["volumes"][1]["emptyDir"]["sizeLimit"],
                expected
            );
        }
    }

    #[test]
    fn sandbox_fallback_and_node_user_ids_are_opt_in() {
        let manifest = manifest_of(&pool());
        assert_eq!(manifest["spec"]["hostUsers"], false);
        assert!(env_of(&manifest)["NIX_CONFIG"].contains("sandbox-fallback = false"));

        let pool = pool_with(json!({ "sandboxFallback": true, "hostUsers": true }));
        let manifest = manifest_of(&pool);
        assert_eq!(manifest["spec"]["hostUsers"], true);
        assert!(env_of(&manifest)["NIX_CONFIG"].contains("sandbox-fallback = true"));
    }

    #[test]
    fn failed_image_pulls_get_time_to_recover() {
        let start = OffsetDateTime::UNIX_EPOCH;
        for (minutes, expected) in [(1, Progress::Waiting), (3, Progress::Ended)] {
            let mut pod = pod_with("Pending", Some("ErrImagePull"));
            pod.status.as_mut().unwrap().start_time = Some(start);
            let now = start + Duration::minutes(minutes);
            assert_eq!(progress_of(Some(&pod), now), expected);
        }
    }

    #[test]
    fn deleted_pod_ends_its_launch() {
        let pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "p", "deletionTimestamp": "2026-12-22T10:00:00Z" },
            "status": { "phase": "Running", "startTime": "2026-12-22T09:00:00Z" },
        }))
        .unwrap();
        let progress = progress_of(Some(&pod), OffsetDateTime::now_utc());
        assert_eq!(progress, Progress::Ended);
    }

    #[test]
    fn pod_keeps_running_until_its_builds_had_time_to_finish() {
        let mut cluster = cluster();
        for (seconds, deadline) in [(None, 3600 + 21600), (Some(60), 3660)] {
            cluster.finish_builds_seconds = seconds.unwrap_or(cluster.finish_builds_seconds);
            let manifest = WorkerPod {
                connection: &connection(),
                launch_id: Uuid::nil(),
                pool_name: "x86",
                pool: &pool(),
                cluster: &cluster,
                server_url: "wss://gradient.example.com/proto",
                worker_id: Uuid::from_u128(7),
            }
            .manifest();
            assert_eq!(manifest["spec"]["activeDeadlineSeconds"], deadline);
        }
    }
}
