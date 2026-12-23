{ lib, runCommand, kubernetes-helm, yq-go, jq }:
let
  chart = lib.fileset.toSource {
    root = ../../helm/gradient-autoscaler;
    fileset = ../../helm/gradient-autoscaler;
  };
in
runCommand "gradient-autoscaler-helm" { nativeBuildInputs = [ kubernetes-helm yq-go jq ]; } ''
  export HOME=$TMPDIR
  helm lint --strict ${chart}
  helm lint --strict ${chart} -f ${chart}/ci/kubernetes-values.yaml
  refused() {
    expected=$1
    shift
    if output=$(helm template check ${chart} -f ${chart}/ci/kubernetes-values.yaml "$@" 2>&1); then
      echo "accepted: $*"
      exit 1
    fi
    [[ $output == *"$expected"* ]] || { echo "$output"; exit 1; }
  }
  refused "different from the release namespace" -n gradient-workers
  refused "set kubernetes.namespace" -n ci --set connections.platform.kubernetes.namespace=
  refused "exactly one" -n ci --set connections.platform.githubActions.repository=acme/runners
  refused "apiKeySecret.name" -n ci --set connections.platform.apiKeySecret=null

  helm template check ${chart} -n ci |
    yq -e 'select(.kind == "Deployment") | .spec.template.spec.automountServiceAccountToken == false' >/dev/null

  helm template check ${chart} -n ci -f ${chart}/ci/kubernetes-values.yaml > $out
  yq -e 'select(.kind == "Deployment") | .spec.template.spec.automountServiceAccountToken == true' $out >/dev/null
  yq -r 'select(.kind == "ConfigMap") | .data."config.json"' $out | jq -e '
    .connections[] | select(.name == "platform") |
    .workerCapabilities == {"eval": false, "secrets": false} and
    (.kubernetes.pools.x86.podOptions |
      .volumes[0].secret.secretName == "worker-credentials" and
      .volumes[1].emptyDir == {} and
      .volumeMounts[0].mountPath == "/run/secrets/worker" and
      .volumeMounts[1].mountPath == "/scratch" and
      .env[0].valueFrom.fieldRef.fieldPath == "spec.nodeName")
  ' >/dev/null
''
