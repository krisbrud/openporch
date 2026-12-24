#!/usr/bin/env bash
# Runs the Kubernetes tests that need a cluster against the current kubeconfig
# context, such as a kind cluster. Creates the service account `openporch` in
# the `default` namespace with cluster-admin, which the tests authenticate as.
set -euo pipefail

kubectl get serviceaccount openporch >/dev/null 2>&1 || kubectl create serviceaccount openporch
kubectl get clusterrolebinding openporch >/dev/null 2>&1 ||
  kubectl create clusterrolebinding openporch --clusterrole=cluster-admin --serviceaccount=default:openporch

view() { kubectl config view --raw --minify -o jsonpath="$1"; }
OPENPORCH_TEST_K8S_SERVER=$(view '{.clusters[0].cluster.server}')
OPENPORCH_TEST_K8S_CA_DATA=$(view '{.clusters[0].cluster.certificate-authority-data}')
OPENPORCH_TEST_K8S_TOKEN=$(kubectl create token openporch --duration=1h)
OPENPORCH_TEST_K8S_CLIENT_CERT=$(view '{.users[0].user.client-certificate-data}')
OPENPORCH_TEST_K8S_CLIENT_KEY=$(view '{.users[0].user.client-key-data}')
export OPENPORCH_TEST_K8S_SERVER OPENPORCH_TEST_K8S_CA_DATA OPENPORCH_TEST_K8S_TOKEN
# Only clusters whose kubeconfig holds a client certificate test that path.
if [ -n "$OPENPORCH_TEST_K8S_CLIENT_CERT" ] && [ -n "$OPENPORCH_TEST_K8S_CLIENT_KEY" ]; then
  export OPENPORCH_TEST_K8S_CLIENT_CERT OPENPORCH_TEST_K8S_CLIENT_KEY
fi

# kind runs pods, so readiness and crash loops are checked too.
export OPENPORCH_TEST_K8S_PODS="${OPENPORCH_TEST_K8S_PODS:-1}"
cargo test -p openporch-drivers --lib k8s:: -- --ignored
