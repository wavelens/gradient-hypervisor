# gradient-hypervisor

Worker deployment tools for [Gradient](https://github.com/wavelens/gradient).

## gradient-autoscaler

Starts temporary Gradient team workers when connected workers cannot handle waiting jobs, and stops them once they are idle. Each connection starts its workers either as GitHub Actions runs or as Kubernetes pods.

- A `worker.demand` webhook from Gradient wakes the service, and a catch-up check runs every `catchUpInterval` seconds.
- A worker starts only for a missing capability: a system, a system feature, or network, secrets and evaluation access that no connected worker eligible for the project offers. A busy but capable worker starts nothing.
- Workers exit after `idleTimeout` seconds without a job or after `maxLifetime` seconds. A worker that has not started yet is stopped again once its demand is gone.
- Runs or pods that can't get a machine within 30 minutes stop and count as failures.
- The service deletes the team worker of a launch after the launch ends, and only deletes workers it registered.
- Two consecutive failed launches on the same runner label or pool pause that label for 10 minutes. Launches that end before the worker connection are failures.

### Kubernetes

- Each pool in `kubernetes.pools` is one kind of worker pod with its system, features, job slots, resources, node selector and tolerations. Workers report exactly the system and the features of their pool.
- `maxJobs` sets the worker's concurrent build slots. A value of zero is rejected during configuration loading.
- For each launch, the service registers a team worker and creates the pod `gradient-worker-<launch id>` with `restartPolicy: Never`. The worker token goes into a Secret of the same name that the pod owns, so deleting the pod deletes the token.
- Pods end their launch on exit, on failure, or when the pod still can't pull the image 2 minutes after start. The service then deletes the pod.
- Workers accept no new work at `maxLifetime` expiry and finish running builds. Kubernetes can stop the pod another `finishBuildsSeconds` seconds later (6 hours by default).
- The service needs `create`, `get`, `list` and `delete` on pods and `create` on secrets in the worker namespace.
- Builds run as separate users. They can't read the worker token. Builds require a Nix sandbox, but most clusters only allow one in pods that have `privileged`. Builds fail without a sandbox. Set `sandboxFallback` on the pool to allow those builds.
- Use `sandboxFallback` only for trusted projects. Builds without the sandbox share the worker's network and readable files.
- Run pools with `privileged` only on dedicated nodes. A build that can leave the sandbox can take control of the node.
- `ephemeralStorage` limits the disk of each pod to 50 GiB by default. A node needs that much free ephemeral storage to run the pod.
- Pods use user namespaces in Kubernetes. The requirements are Kubernetes 1.33, containerd 2.0 and Linux 6.3 or later. Set `hostUsers` on older nodes.

### GitHub Actions

- The service creates or repairs the Gradient team webhook, the GitHub repository webhook and `.github/workflows/gradient-worker.yml` on the default branch.
- The workflow file on the default branch must be the one that the service wrote. Only then can the service start a run and issue a worker token. To use a different workflow file, set `allowEditedWorkflowFile`.
- Without the first line `# managed by gradient-autoscaler v...`, the service stops rewriting that file. Workers then start only with `allowEditedWorkflowFile`.
- Protect the default branch of the runner repository. Anyone who can push to that repository can get a team worker token when `allowEditedWorkflowFile` is set.
- The service doesn't start runs on public repositories unless `allowPublicRepo` is set. Anyone can read the worker logs, which contain derivation paths and project IDs.
- Each run exchanges its GitHub OIDC token for a one-time Gradient worker token, so worker tokens never appear in workflow inputs or logs.
- GitHub and GitHub-hosted runners must reach both `publicUrl` and the Gradient server's `/proto` endpoint.
- `ubuntu-latest` and `ubuntu-24.04-arm` are enabled by default. `macos-latest`, larger runners and self-hosted runners are detected but only used once listed in `allowedKinds`.
- Offline runners start no job. The service only uses the first custom label of each self-hosted runner.
- Runs start `gradient-worker` from `github:wavelens/gradient/v<server version>#gradient` unless `workerFlake` is set. Point `workerSubstituters` and `workerTrustedPublicKeys` at a cache holding that closure, or every run builds Gradient from source.

### Requirements

- Tasks using the autoscaler need `wait_for_workers`, so evaluations wait for a worker to start instead of aborting after 300 seconds.
- Gradient must reach `publicUrl` for the `worker.demand` webhook.
- The API key belongs to a user with the Admin role in the team.

## Images

| Package | Contents |
| --- | --- |
| `gradient-worker-image` | `gradient-worker`, Gradient's Nix, git, ssh and CA certificates, with a registered store |
| `gradient-autoscaler-image` | `gradient-autoscaler` and CA certificates |

```sh
nix build .#gradient-worker-image
skopeo copy docker-archive:result docker://registry.example.com/gradient-worker:2.1.2
```

The worker image uses the `gradient` flake input. Match it to the server version, or build an image for another Gradient package with `lib.mkWorkerImage { pkgs, gradient, gradient-nix }`.

## Helm

`helm/gradient-autoscaler` deploys the autoscaler into a cluster: a Deployment with a state volume, its config, a Service, an optional Ingress for `/c/`, and a ServiceAccount with a Role in every worker namespace.

Create the worker namespace before installation. Keep the worker namespace separate from the autoscaler namespace. A service account that can create pods can read every Secret in its namespace.

```sh
kubectl create namespace gradient-workers
kubectl create secret generic gradient-api-key --from-file=api-key=./api-key
helm install autoscaler ./helm/gradient-autoscaler -f values.yaml
```

`helm/gradient-autoscaler/ci/kubernetes-values.yaml` shows a Kubernetes and a GitHub Actions connection. A connection inside the cluster talks to the API server with its service account; `apiServer`, `tokenFile` and `caFile` are only needed outside it.

## NixOS

```nix
{
  inputs.gradient-hypervisor.url = "github:wavelens/gradient-hypervisor";

  outputs = { nixpkgs, gradient-hypervisor, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        gradient-hypervisor.nixosModules.gradient-autoscaler
        {
          services.gradient-autoscaler = {
            enable = true;
            publicUrl = "https://autoscaler.example.com";
            connections.cluster = {
              gradientUrl = "https://gradient.example.com";
              team = "platform";
              apiKeyFile = "/run/secrets/gradient-api-key";
              kubernetes = {
                apiServer = "https://k8s.example.com:6443";
                tokenFile = "/run/secrets/kubernetes-token";
                namespace = "gradient-workers";
                image = "registry.example.com/gradient-worker:2.1.2";
                pools.x86 = { system = "x86_64-linux"; cpu = "8"; memory = "32Gi"; };
              };
            };
            connections.actions = {
              gradientUrl = "https://gradient.example.com";
              team = "platform";
              apiKeyFile = "/run/secrets/gradient-api-key";
              githubActions = {
                tokenFile = "/run/secrets/github-token";
                repository = "acme/gradient-runners";
              };
            };
          };
        }
      ];
    };
  };
}
```
