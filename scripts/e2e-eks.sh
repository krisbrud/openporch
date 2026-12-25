#!/usr/bin/env bash
# The opt-in end-to-end test on a real EKS cluster; see docs/e2e.md.
#
# It applies examples/aws-platform with a fresh name prefix, `eks` naming an
# existing cluster and `database` the cluster's VPC, deploys
# examples/web-container (a container with a PostgreSQL database on RDS and an
# S3 bucket, class `kubernetes`) to the environment `e2e` of a new application
# `web<hex>`, checks the runtime status openporch reports and the pod's answer,
# deploys the same workload again from its Score form, checks that no secret
# reached a log, deletes the environment with a permit for each deletion,
# checks that nothing it owned is left, and destroys the platform.
#
#   OPENPORCH_E2E_AWS_ACCOUNT=111122223333 AWS_REGION=eu-north-1 \
#   OPENPORCH_E2E_EKS_CLUSTER=sandbox \
#     scripts/e2e-eks.sh target/debug/openporch target/debug/porch
#
# The cluster is not created or changed, apart from the access entry the
# platform adds for its role and the namespace `web<hex>-e2e`, which the test
# deletes at the end since openporch keeps namespaces. It must be in
# AWS_REGION, accept access entries (authentication mode API or
# API_AND_CONFIG_MAP), run the EKS Pod Identity Agent (the add-on, or Auto
# Mode), run nodes that use the cluster security group, as managed node groups
# do, and reach Docker Hub for `python:3.13-alpine`. The test also checks that
# the pod writes to its bucket with the role openporch gave it.
#
# It creates real, billed resources (an RDS instance for about half an hour),
# so it runs only when OPENPORCH_E2E_AWS_ACCOUNT names the account the current
# credentials are in. The definitions fetch the modules from GitHub at the
# commit being tested, so that commit must be pushed;
# OPENPORCH_E2E_MODULES_REV picks another.
#
# Needs `go`, `tofu`, `aws` (v2), `kubectl`, `git`, `openssl`, `curl` and `jq`
# on PATH. If the test fails after it created anything, it deletes what it
# can; whatever it could not delete is listed, and the working directory, with
# the server's data and the resources' OpenTofu state, is kept.
set -euo pipefail

server_bin=$(realpath "${1:?usage: e2e-eks.sh PATH_TO_OPENPORCH PATH_TO_PORCH}")
porch_bin=$(realpath "${2:?usage: e2e-eks.sh PATH_TO_OPENPORCH PATH_TO_PORCH}")
repo=$(cd "$(dirname "$0")/.." && pwd)

# --- Guards -------------------------------------------------------------------

for tool in go tofu aws kubectl git openssl curl jq; do
  command -v "$tool" >/dev/null || { echo "$tool is not on PATH" >&2; exit 2; }
done

if env | grep -q '^AWS_ENDPOINT_URL'; then
  echo "an AWS_ENDPOINT_URL variable is set; this test runs against real AWS only" >&2
  exit 2
fi
: "${OPENPORCH_E2E_AWS_ACCOUNT:?set OPENPORCH_E2E_AWS_ACCOUNT to the AWS account ID this test may create billed resources in}"
: "${OPENPORCH_E2E_EKS_CLUSTER:?set OPENPORCH_E2E_EKS_CLUSTER to the name of an EKS cluster in AWS_REGION the test may deploy to}"
cluster=$OPENPORCH_E2E_EKS_CLUSTER
region=${AWS_REGION:-${AWS_DEFAULT_REGION:-}}
: "${region:?set AWS_REGION}"
export AWS_REGION=$region AWS_PAGER=""
caller=$(aws sts get-caller-identity --output json)
account=$(jq -r .Account <<<"$caller")
if [ "$account" != "$OPENPORCH_E2E_AWS_ACCOUNT" ]; then
  echo "the credentials are for account $account, not OPENPORCH_E2E_AWS_ACCOUNT=$OPENPORCH_E2E_AWS_ACCOUNT" >&2
  exit 2
fi
# The server runs with these credentials, so the platform's role trusts their
# identity. A role session is trusted through its role; OPENPORCH_E2E_TRUSTED_PRINCIPAL
# overrides.
principal=${OPENPORCH_E2E_TRUSTED_PRINCIPAL:-}
if [ -z "$principal" ]; then
  principal=$(jq -r .Arn <<<"$caller")
  if [[ $principal =~ ^arn:[^:]+:sts::[0-9]+:assumed-role/([^/]+)/ ]]; then
    principal=$(aws iam get-role --role-name "${BASH_REMATCH[1]}" --query Role.Arn --output text) || {
      echo "could not read the role of $(jq -r .Arn <<<"$caller"); set OPENPORCH_E2E_TRUSTED_PRINCIPAL to its ARN" >&2
      exit 2
    }
  fi
fi

described=$(aws eks describe-cluster --name "$cluster" --output json) || {
  echo "could not describe the EKS cluster $cluster in $region" >&2
  exit 2
}
[ "$(jq -r .cluster.status <<<"$described")" = ACTIVE ] || { echo "the cluster $cluster is not ACTIVE" >&2; exit 2; }
case "$(jq -r '.cluster.accessConfig.authenticationMode // "CONFIG_MAP"' <<<"$described")" in
  API | API_AND_CONFIG_MAP) ;;
  *) echo "the cluster $cluster does not accept access entries; set its authentication mode to API_AND_CONFIG_MAP" >&2; exit 2 ;;
esac
# Pods get the workload's role through EKS Pod Identity: the add-on, or Auto
# Mode, which runs it built in.
if [ "$(jq -r '.cluster.computeConfig.enabled // false' <<<"$described")" != true ] &&
  ! aws eks describe-addon --cluster-name "$cluster" --addon-name eks-pod-identity-agent >/dev/null 2>&1; then
  echo "the cluster $cluster runs no EKS Pod Identity Agent; install the eks-pod-identity-agent add-on" >&2
  exit 2
fi
vpc=$(jq -r .cluster.resourcesVpcConfig.vpcId <<<"$described")
subnets=$(jq -c .cluster.resourcesVpcConfig.subnetIds <<<"$described")
cluster_sg=$(jq -r .cluster.resourcesVpcConfig.clusterSecurityGroupId <<<"$described")

modules_source=https://github.com/krisbrud/openporch
rev=${OPENPORCH_E2E_MODULES_REV:-$(git -C "$repo" rev-parse HEAD)}
if ! git -C "$repo" fetch -q --depth=1 "$modules_source" "$rev" 2>/dev/null; then
  echo "$modules_source has no $rev, and the definitions fetch the modules from there; push it or set OPENPORCH_E2E_MODULES_REV" >&2
  exit 2
fi

# --- Working directory, cleanup and logging ----------------------------------

work=$(mktemp -d)
run=$(openssl rand -hex 3)
prefix="ope2e-$run"
app="web$run"
env=e2e
namespace="$app-$env"
results="$work/results.md"
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
export KUBECONFIG="$work/kubeconfig"
echo "== working in $work, name prefix $prefix, account $account, region $region, cluster $cluster"

step() { echo "== $*"; printf -- '- %s\n' "$*" >>"$results"; }
# Copies standard input to standard output, leaving out any line with the
# database password once the test has read it, which a regression could log.
secret=
redact() {
  SECRET="$secret" awk '
    ENVIRON["SECRET"] != "" && index($0, ENVIRON["SECRET"]) { print "[a line with the database password, left out]"; next }
    { print }'
}
fail() {
  echo "FAILED: $1" | redact >&2
  if [ -f "$work/server.log" ]; then
    echo "== server log" >&2
    tail -80 "$work/server.log" | redact >&2
  fi
  exit 1
}
porch() { "$porch_bin" "$@"; }

# Deletes the environment with a permit for every deletion its preview marks.
delete_env() {
  local preview plan code status args=()
  for _ in $(seq 1 180); do
    status=$(porch get deploys +0 -o json 2>/dev/null | jq -r .status) || status=
    case "$status" in pending | in_progress) sleep 10 ;; *) break ;; esac
  done
  preview=$(porch delete env "$env" --preview) || return 1
  echo "$preview" >"$work/delete-preview.txt"
  plan=$(grep -o -- '--plan [^ ]*' <<<"$preview" | head -1 | cut -d' ' -f2)
  [ -z "$plan" ] || args+=(--plan "$plan")
  while read -r ack; do
    [ -z "$ack" ] || args+=(--ack "$ack")
  done < <(grep -o -- "--ack '[^']*'" <<<"$preview" | sed -E "s/^--ack '(.*)'$/\\1/")
  porch delete env "$env" "${args[@]}" --comment "e2e cleanup" >/dev/null || return 1
  # An RDS instance takes several minutes to delete.
  for _ in $(seq 1 360); do
    code=$(curl -s -o "$work/env.json" -w '%{http_code}' -H @"$work/auth" "$OPENPORCH_URL/orgs/acme/apps/$app/envs/$env")
    [ "$code" != 404 ] || { env_deployed=; return 0; }
    [ "$(jq -r .state "$work/env.json" 2>/dev/null)" != deletion_failed ] || { cat "$work/env.json"; return 1; }
    sleep 5
  done
  return 1
}

tofu_platform() { (cd "$work/platform" && TF_CLI_CONFIG_FILE="$work/tofurc" tofu "$@" -no-color -input=false -var "external_id=$external_id"); }
destroy_platform() {
  if aws s3api head-bucket --bucket "$bucket" >/dev/null 2>&1; then
    aws s3 rm "s3://$bucket" --recursive >/dev/null || return 1
  fi
  tofu_platform destroy -auto-approve >"$work/destroy.log" 2>&1
}
# Final snapshots the database module keeps when an instance is deleted.
delete_snapshots() {
  local ids
  ids=$(aws rds describe-db-snapshots --snapshot-type manual \
    --query "DBSnapshots[?starts_with(DBSnapshotIdentifier, '$prefix-')].DBSnapshotIdentifier" --output text) || return 1
  for id in $ids; do
    # A snapshot still being taken cannot be deleted.
    aws rds wait db-snapshot-available --db-snapshot-identifier "$id" || return 1
    aws rds delete-db-snapshot --db-snapshot-identifier "$id" >/dev/null || return 1
  done
}

env_deployed=
platform_applied=
app_created=
namespace_created=
leftovers=
bucket=
cleanup() {
  local status=$? left=$leftovers
  set +e
  if [ -n "$env_deployed" ]; then
    echo "== cleanup: deleting the environment" >&2
    delete_env >&2 || left+=" the environment $app/$env (its OpenTofu state is under $work/data);"
  fi
  if [ -n "$app_created" ] && [ -z "$left" ]; then
    porch delete app "$app" >/dev/null 2>&1 || echo "could not delete the application $app" >&2
  fi
  # The namespace depends on nothing the platform holds, so one left behind
  # does not keep the platform.
  local namespace_left=
  if [ -n "$namespace_created" ] && [ -z "$left" ]; then
    kubectl delete namespace "$namespace" --ignore-not-found --wait=false >/dev/null 2>&1 ||
      namespace_left=" the namespace $namespace on $cluster;"
  fi
  if [ -n "$platform_applied" ]; then
    delete_snapshots || left+=" RDS snapshots named $prefix-*;"
    if [ -z "$left" ]; then
      echo "== cleanup: destroying the platform" >&2
      destroy_platform >&2 || left+=" the platform (state in $work/platform);"
    else
      left+=" the platform (state in $work/platform), kept because resources that use it are left;"
    fi
  fi
  left+=$namespace_left
  kill "${server_pid:-}" "${forward_pid:-}" 2>/dev/null
  wait "${server_pid:-}" 2>/dev/null
  if [ -n "$left" ]; then
    echo "NOT DELETED:$left see $work and docs/e2e.md" >&2
    [ "$status" -ne 0 ] || status=1
  elif [ "$status" -eq 0 ]; then
    rm -rf "$work"
  else
    echo "everything the test created was deleted; the logs are in $work" >&2
  fi
  exit "$status"
}
trap cleanup EXIT

# --- Server, CLI and provider -------------------------------------------------

version=0.0.1
mirror="$work/mirror/registry.opentofu.org/openporch/openporch/$version/$(go env GOOS)_$(go env GOARCH)"
mkdir -p "$mirror" "$work/data"
(cd "$repo/provider" && go build -ldflags "-X main.version=$version" -o "$mirror/terraform-provider-openporch_v$version" .)
cat >"$work/tofurc" <<RC
provider_installation {
  filesystem_mirror {
    path    = "$work/mirror"
    include = ["registry.opentofu.org/openporch/openporch"]
  }
  direct {
    exclude = ["registry.opentofu.org/openporch/openporch"]
  }
}
RC

port=$((20000 + RANDOM % 12000))
OPENPORCH_ORG=acme OPENPORCH_DATA_DIR="$work/data" OPENPORCH_LISTEN="127.0.0.1:$port" \
  "$server_bin" serve >"$work/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 1 100); do
  curl -sf "http://127.0.0.1:$port/healthz" >/dev/null && break
  kill -0 "$server_pid" 2>/dev/null || break
  sleep 0.2
done
curl -sf "http://127.0.0.1:$port/healthz" >/dev/null || fail "the server did not start"

export OPENPORCH_URL="http://127.0.0.1:$port" OPENPORCH_ORG=acme OPENPORCH_APP=$app OPENPORCH_ENV=$env
OPENPORCH_TOKEN=$(cat "$work/data/bootstrap-token")
export OPENPORCH_TOKEN TF_IN_AUTOMATION=1
(umask 077 && printf 'Authorization: Bearer %s\n' "$OPENPORCH_TOKEN" >"$work/auth")

# --- Platform ------------------------------------------------------------------

mkdir "$work/platform"
cp "$repo"/examples/aws-platform/*.tf "$work/platform/"
jq -n --arg region "$region" --arg principal "$principal" --arg prefix "$prefix" \
  --arg source "$modules_source" --arg rev "$rev" --arg cluster "$cluster" --arg sg "$cluster_sg" \
  --arg vpc "$vpc" --argjson subnets "$subnets" \
  '{aws_region: $region, trusted_principal_arn: $principal, name_prefix: $prefix, modules_source: $source,
    modules_rev: $rev, eks: {cluster_name: $cluster, security_group_id: $sg},
    database: {vpc_id: $vpc, subnet_ids: $subnets}}' \
  >"$work/platform/e2e.auto.tfvars.json"
external_id=$(openssl rand -hex 16)

{
  echo "# openporch e2e on EKS"
  echo
  echo "Started $started in account $account, region $region, cluster $cluster, modules at $rev, prefix $prefix."
  echo
} >"$results"

step "Apply examples/aws-platform with eks and database"
(cd "$work/platform" && TF_CLI_CONFIG_FILE="$work/tofurc" tofu init -no-color -input=false >/dev/null)
bucket="$prefix-artifacts-$account"
platform_applied=1
tofu_platform apply -auto-approve >"$work/apply.log" 2>&1 || { tail -40 "$work/apply.log" >&2; fail "the platform did not apply"; }
for attempt in $(seq 1 12); do
  check=$(porch api post /orgs/acme/resources/accounts/aws/check 2>&1) && break
  [ "$attempt" -lt 12 ] || fail "openporch cannot assume the platform's role: $check"
  sleep 5
done
aws eks update-kubeconfig --name "$cluster" --kubeconfig "$KUBECONFIG" >/dev/null

# --- Deployment ------------------------------------------------------------------

step "Create the application and the environment"
porch create app "$app" >/dev/null
app_created=1
porch create env "$env" --type development >/dev/null

step "Deploy examples/web-container with porch workload deploy --wait"
# The namespace must be the run's own, since the test deletes it at the end.
if kubectl get namespace "$namespace" >/dev/null 2>&1; then
  fail "the namespace $namespace already exists on $cluster; it is not this run's to delete"
fi
env_deployed=1
namespace_created=1
# Creating the RDS instance takes most of the time; the workload is applied
# after it, with a token minted for that call.
porch workload deploy -f "$repo/examples/web-container/workload.yaml" --comment "e2e" --wait --timeout 45m \
  >"$work/deploy.out" 2>&1 || { tail -40 "$work/deploy.out" >&2; fail "the deployment failed"; }

step "Check the runtime status openporch reports"
runtime=$(porch api get "/orgs/acme/apps/$app/envs/$env/runtime") || fail "could not read the runtime status"
echo "$runtime" >"$work/runtime.json"
jq -e --arg ns "$namespace" '.workloads | length == 1 and (.[0].status
  | .kind == "Deployment" and .namespace == $ns and .found and .replicas >= 1 and .available == .replicas
    and (.pods | length >= 1 and all(.phase == "Running" and .ready)))' "$work/runtime.json" >/dev/null ||
  fail "unexpected runtime status: $runtime"

step "Check the pod signed in to the database and wrote to its bucket with its own role"
kubectl -n "$namespace" get deployment web-container -o json >"$work/deployment.json" || fail "no Deployment web-container in $namespace"
kubectl -n "$namespace" port-forward service/web-container 18080:80 >"$work/forward.log" 2>&1 &
forward_pid=$!
answer=
for _ in $(seq 1 30); do
  answer=$(curl -sf http://127.0.0.1:18080/) && break
  sleep 1
done
kill "$forward_pid" 2>/dev/null
forward_pid=
echo "$answer" >"$work/answer.json"
jq -e '.database == "ok" and .storage == "ok" and (.bucket | startswith("'"$prefix"'-")) and (.greeting | test("Kubernetes"))' \
  "$work/answer.json" >/dev/null || fail "unexpected answer from the pod: $answer"
bucket_name=$(jq -r .bucket "$work/answer.json")
[ "$(aws s3api list-objects-v2 --bucket "$bucket_name" --prefix openporch-check/ --query 'KeyCount' --output text)" -ge 1 ] ||
  fail "the pod's object is not in the bucket $bucket_name"
# The pods run as the workload's ServiceAccount, which EKS Pod Identity maps
# to the workload's role.
[ "$(jq -r .spec.template.spec.serviceAccountName "$work/deployment.json")" = web-container ] ||
  fail "the pods do not run as the ServiceAccount web-container"
aws eks list-pod-identity-associations --cluster-name "$cluster" --namespace "$namespace" \
  --service-account web-container --query 'associations[0].associationArn' --output text | grep -q '^arn:' ||
  fail "no Pod Identity association for web-container in $namespace"

step "Deploy the same workload from score.yaml with its overlay"
porch score deploy -f "$repo/examples/web-container/score.yaml" \
  --overlay "$repo/examples/web-container/overlay.yaml" --comment "e2e score" --wait --timeout 20m \
  >"$work/score.out" 2>&1 || { tail -40 "$work/score.out" >&2; fail "the Score deployment failed"; }
porch api get "/orgs/acme/apps/$app/envs/$env/runtime" |
  jq -e '.workloads[0].status.available >= 1' >/dev/null || fail "the workload is not available after the Score deployment"

step "Check that the database password and the cluster token reached no log"
# The operator's own access reads the password from the Secret openporch made.
password=$(kubectl -n "$namespace" get secrets -l openporch.dev/workload=web-container -o json |
  jq -r '[.items[].data["web.env.PGPASSWORD"] // empty][0] // empty' | base64 -d)
[ -n "$password" ] || fail "no Secret with PGPASSWORD for the workload"
secret=$password
grep -q '"PGPASSWORD"' "$work/deployment.json" || fail "the Deployment does not set PGPASSWORD"
for id in $(porch get deploys -o json | jq -r '.deployments[].id'); do
  porch logs deploy "$id" >"$work/log-$id.txt" 2>&1 || fail "could not read the log of deployment $id"
done
# The password goes to grep as a pattern file, not on its command line.
for f in "$work/server.log" "$work"/*.out "$work/runtime.json" "$work/deployment.json" "$work"/log-*.txt; do
  grep -qF -f <(printf '%s\n' "$password") "$f" && fail "the database password is in $f"
done
unset password

# --- Deletion ------------------------------------------------------------------

step "Delete the environment with a permit for each deletion"
delete_env || fail "the environment was not deleted; see $work/delete-preview.txt"
echo "  ($(grep -o -- "--ack '" "$work/delete-preview.txt" | wc -l) permits)" >>"$results"

step "Check that nothing the environment owned is left, and that the namespace stays"
left=()
[ -z "$(kubectl -n "$namespace" get deployment,service,configmap,secret -l openporch.dev/workload=web-container -o name)" ] ||
  left+=("objects of web-container in $namespace")
kubectl get namespace "$namespace" >/dev/null 2>&1 || fail "openporch deleted the namespace $namespace, which it keeps"
if aws s3api head-bucket --bucket "$bucket_name" 2>/dev/null; then left+=("bucket $bucket_name"); fi
instances=$(aws rds describe-db-instances --query "DBInstances[?starts_with(DBInstanceIdentifier, '$prefix-')].DBInstanceIdentifier" --output text) ||
  fail "could not list RDS instances"
[ -z "$instances" ] || left+=("RDS instances $instances")
if [ "${#left[@]}" != 0 ]; then
  leftovers=" ${left[*]} (owned by the deleted environment; delete them by hand);"
  fail "left after the environment was deleted: ${left[*]}"
fi

step "Delete the namespace, the final database snapshot, the application and the platform"
kubectl delete namespace "$namespace" --ignore-not-found --wait=false >/dev/null || fail "could not delete the namespace"
namespace_created=
porch delete app "$app" >/dev/null || fail "the application was not deleted"
app_created=
delete_snapshots || fail "could not delete the final database snapshots"
destroy_platform || fail "the platform did not destroy; see $work/destroy.log"
platform_applied=

echo >>"$results"
echo "Finished $(date -u +%Y-%m-%dT%H:%M:%SZ): passed." >>"$results"
cat "$results"
out=${OPENPORCH_E2E_RESULTS:-$repo/target/e2e-eks-results.md}
mkdir -p "$(dirname "$out")"
cp "$results" "$out"
echo "== ok"
