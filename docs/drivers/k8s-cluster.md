# The Kubernetes cluster drivers

A `k8s-cluster` resource tells the Kubernetes workload driver how to reach a
cluster. Two built-in drivers provide it. Neither creates, changes or deletes a
cluster: deleting the resource leaves the cluster as it is, and previews report
no effects.

Both output:

| Output | Kind | Contents |
| --- | --- | --- |
| `name` | value | The cluster's name |
| `server` | value | The API server's `https://` URL |
| `ca_data` | value | The CA that signs the server's certificate, base64 PEM as in a kubeconfig |
| `region` | value | EKS only: the cluster's AWS region |
| `loadbalancer` | value | EKS only, when given: the load balancer in front of the cluster's ingress |
| `token` | secret | A bearer token |
| `client_cert`, `client_key` | secret | Static clusters only, instead of a token: a client certificate and its key |

`k8s-cluster` is an implicit type: a definition only enters the graph when a
Kubernetes workload definition references its outputs.

## `openporch/k8s-cluster-static`

For a cluster whose address and credentials you already have, such as kind,
k3s or a managed cluster with a long-lived service account token.

| Input | Kind | Required | Meaning |
| --- | --- | --- | --- |
| `server` | value | yes | The API server's URL; it must be `https://` |
| `ca_data` | value | no | The server's CA, PEM or base64 PEM. Without it the server must present a publicly trusted certificate |
| `name` | value | no | The cluster's name; defaults to the server's host |
| `token` | secret | one of | A bearer token, such as a service account token |
| `client_cert`, `client_key` | secret | one of | A client certificate and its private key, PEM or base64 PEM |

```json
{
  "id": "kind",
  "type": "k8s-cluster",
  "driver_type": "openporch/k8s-cluster-static",
  "driver_inputs": {
    "values": {"name": "kind", "server": "https://127.0.0.1:6443", "ca_data": "LS0tLS1CRUdJTi…"},
    "secret_refs": {"token": {"value": "eyJhbGciOi…"}}
  },
  "criteria": [{"env_type": "development"}]
}
```

Every deployment checks that the cluster accepts the credentials by reading
its API discovery document (`GET /api`), which needs an authenticated user. A
refused credential (`401`) fails the resource; an unreachable server is a
temporary failure that is retried within the deployment's deadline. Errors
never show the token or key.

## `openporch/k8s-cluster-eks`

For an EKS cluster, reached with the definition's cloud account. No credential
for the cluster is stored in openporch.

| Input | Required | Meaning |
| --- | --- | --- |
| `name` | yes | The EKS cluster's name |
| `region` | no | Its region; defaults to the cloud account's region |
| `loadbalancer` | no | Passed through as the `loadbalancer` output |

The definition needs a `driver_account`. Each deployment calls EKS
`DescribeCluster` with the account's fresh credentials, which needs
`eks:DescribeCluster` on the cluster, and mints a token the way
`aws-iam-authenticator` and `aws eks get-token` do: a presigned STS
`GetCallerIdentity` URL with the cluster's name in the signed `x-k8s-aws-id`
header. The cluster must map the account's IAM role to a Kubernetes identity,
through an EKS access entry or the `aws-auth` config map.

```json
{
  "id": "eks-dev",
  "type": "k8s-cluster",
  "driver_type": "openporch/k8s-cluster-eks",
  "driver_account": "aws-dev",
  "driver_inputs": {
    "values": {"name": "shop-dev", "region": "eu-north-1", "loadbalancer": "a1b2.elb.eu-north-1.amazonaws.com"}
  },
  "criteria": [{"env_type": "development"}]
}
```

A token is valid for about fifteen minutes. A deployment can take longer, such
as when it creates a database before the workload, and a workload may be
removed days later, so the token is never taken from storage: before a
resource that uses it is changed, deleted or has its runtime status read, the
cluster resource is observed, which mints a fresh token for that one call.
Recovering an operation whose outcome is unknown observes the cluster the same
way. Nothing is stored. Should the observation fail, or take longer than a
minute, the stored token is used and the resource's log says so (recovery keeps no
log of its observations, so there the fallback is silent). One call
that itself runs longer than fifteen minutes, such as a workload rollout with
a longer `deploy.timeout`, can still see its token expire partway through.

A cluster still being created is a temporary failure; a deleted or failed one
fails the resource. `AWS_ENDPOINT_URL_EKS` or `AWS_ENDPOINT_URL` on the server
sends `DescribeCluster` elsewhere, as for an emulator; tokens always presign the
real regional STS endpoint, which EKS checks.

## Testing against a cluster

`real_static_cluster` in `crates/drivers/src/k8s/tests.rs` runs the static
driver against a real API server. CI runs it on kind:

```sh
kind create cluster --name openporch
kubectl create serviceaccount openporch
kubectl create clusterrolebinding openporch --clusterrole=cluster-admin --serviceaccount=default:openporch
export OPENPORCH_TEST_K8S_SERVER=$(kubectl config view --raw --minify -o jsonpath='{.clusters[0].cluster.server}')
export OPENPORCH_TEST_K8S_CA_DATA=$(kubectl config view --raw --minify -o jsonpath='{.clusters[0].cluster.certificate-authority-data}')
export OPENPORCH_TEST_K8S_TOKEN=$(kubectl create token openporch)
export OPENPORCH_TEST_K8S_CLIENT_CERT=$(kubectl config view --raw --minify -o jsonpath='{.users[0].user.client-certificate-data}')
export OPENPORCH_TEST_K8S_CLIENT_KEY=$(kubectl config view --raw --minify -o jsonpath='{.users[0].user.client-key-data}')
cargo test -p openporch-drivers real_static_cluster -- --ignored
```

The client certificate variables are optional. `just test-k8s` does the same
on an existing cluster in the current kubeconfig context, through
`scripts/test-k8s.sh`.
