#!/usr/bin/env bash
# Applies the example platform against a dev server and an AWS endpoint, checks
# what the server then holds and that a Lambda workload with a table, a queue
# and a bucket plans against it, checks that a second plan changes nothing, and
# destroys it again. CI points AWS at Floci:
#
#   AWS_ENDPOINT_URL=http://localhost:4566 AWS_ACCESS_KEY_ID=test \
#     AWS_SECRET_ACCESS_KEY=test examples/aws-platform/test.sh target/debug/openporch
#
# Usage: examples/aws-platform/test.sh PATH_TO_OPENPORCH_BINARY
# Needs `go`, `tofu`, `curl` and `jq` on PATH.
set -euo pipefail

server_bin=$(realpath "${1:?usage: test.sh PATH_TO_OPENPORCH_BINARY}")
example=$(cd "$(dirname "$0")" && pwd)
provider_dir=$(cd "$example/../../provider" && pwd)
work=$(mktemp -d)
cleanup() {
  # Whatever an apply that failed half way created is destroyed too; the
  # directory, with the server's data and token, is kept only if that fails.
  local keep=
  if [ -n "${applying:-}" ]; then
    if ! (cd "$work/platform" && tofu destroy -no-color -input=false -auto-approve "${vars[@]}" >/dev/null 2>&1); then
      echo "could not destroy what the test created; see $work" >&2
      keep=1
    fi
  fi
  kill "${server_pid:-}" 2>/dev/null || true
  [ -n "$keep" ] || rm -rf "$work"
}
trap cleanup EXIT
fail() {
  echo "$1" >&2
  echo "== server log" >&2
  tail -50 "$work/server.log" >&2
  exit 1
}

# The provider, built and installed from a filesystem mirror.
version=0.0.1
mirror="$work/mirror/registry.opentofu.org/openporch/openporch/$version/$(go env GOOS)_$(go env GOARCH)"
mkdir -p "$mirror" "$work/data"
(cd "$provider_dir" && go build -ldflags "-X main.version=$version" -o "$mirror/terraform-provider-openporch_v$version" .)

# Below Linux's ephemeral port range, so the port is rarely taken.
port=$((20000 + RANDOM % 12000))
# `public_url` turns the OIDC issuer on, for the `aws-identity` variant. The
# issuer is not reachable from AWS here; the variant is applied, not checked.
cat >"$work/openporch.toml" <<TOML
org = "acme"
data_dir = "$work/data"
public_url = "https://porch.example.com"
TOML
OPENPORCH_CONFIG="$work/openporch.toml" OPENPORCH_LISTEN="127.0.0.1:$port" \
  "$server_bin" serve >"$work/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 1 100); do
  curl -sf "http://127.0.0.1:$port/healthz" >/dev/null && break
  kill -0 "$server_pid" 2>/dev/null || break
  sleep 0.2
done
# A server that exited may have found the port taken by another one.
if ! kill -0 "$server_pid" 2>/dev/null || ! curl -sf "http://127.0.0.1:$port/healthz" >/dev/null; then
  echo "the server did not start:" >&2
  cat "$work/server.log" >&2
  exit 1
fi

export OPENPORCH_URL="http://127.0.0.1:$port" OPENPORCH_ORG=acme
OPENPORCH_TOKEN=$(cat "$work/data/bootstrap-token")
export OPENPORCH_TOKEN TF_IN_AUTOMATION=1
# The token goes to curl in a file, not on its command line.
(umask 077 && printf 'Authorization: Bearer %s\n' "$OPENPORCH_TOKEN" >"$work/auth")
api() { curl -sf -H @"$work/auth" "$OPENPORCH_URL/orgs/acme/$1"; }
post() { curl -sS --fail-with-body -H @"$work/auth" -H 'Content-Type: application/json' -d "$2" "$OPENPORCH_URL/orgs/acme/$1"; }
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
export TF_CLI_CONFIG_FILE="$work/tofurc"

mkdir "$work/platform"
cp "$example"/*.tf "$work/platform/"
if [ -n "${AWS_ENDPOINT_URL:-}" ]; then
  # An emulator serves buckets by path, not by host name.
  cat >"$work/platform/emulator_override.tf" <<'TF'
provider "aws" {
  s3_use_path_style = true
}
TF
fi
cd "$work/platform"
vars=(
  -var "trusted_principal_arn=${OPENPORCH_TEST_TRUSTED_PRINCIPAL:-arn:aws:iam::000000000000:root}"
  -var "external_id=a-test-external-id"
  -var "aws_region=${AWS_REGION:-us-east-1}"
)

echo "== tofu apply"
tofu init -no-color -input=false >/dev/null
applying=1
tofu apply -no-color -input=false -auto-approve "${vars[@]}" || fail "the platform did not apply"

echo "== the server has the platform"
defs=$(api resources/defs | jq -c '[.[] | {id, type, driver_type, driver_account}] | sort_by(.id)') || fail "could not list definitions"
expected='[
  {"id":"aws-lambda-workload","type":"workload","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"base-env","type":"base-env","driver_type":"openporch/none","driver_account":null},
  {"id":"dns","type":"dns","driver_type":"openporch/echo","driver_account":null},
  {"id":"dynamodb-table","type":"dynamodb-table","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"dynamodb-table-policy","type":"aws-policy","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"s3","type":"s3","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"s3-policy","type":"aws-policy","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"sns-topic","type":"sns-topic","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"sns-topic-policy","type":"aws-policy","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"sqs","type":"sqs","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"sqs-policy","type":"aws-policy","driver_type":"openporch/opentofu","driver_account":"aws"},
  {"id":"workload-none","type":"workload","driver_type":"openporch/none","driver_account":null}
]'
[ "$defs" = "$(jq -c . <<<"$expected")" ] || fail "unexpected definitions: $defs"
lambda=$(api resources/defs/aws-lambda-workload) || fail "could not read the Lambda definition"
[ "$(jq -c '[.criteria[].class]' <<<"$lambda")" = '["aws-lambda"]' ] || fail "the Lambda definition does not match class aws-lambda: $lambda"
[ "$(jq -r '.driver_inputs.values.source.path' <<<"$lambda")" = examples/modules/aws-lambda-workload ] || fail "the Lambda definition's module: $lambda"
classes=$(api resources/types/workload/classes) || fail "could not list classes"
jq -e 'any(.[]; .id == "aws-lambda")' <<<"$classes" >/dev/null || fail "no aws-lambda class: $classes"
env_types=$(api env-types) || fail "could not list environment types"
jq -e 'any(.[]; .id == "production")' <<<"$env_types" >/dev/null || fail "no production environment type: $env_types"
account=$(api resources/accounts/aws) || fail "could not read the cloud account"
[ "$(jq -r .type <<<"$account")" = aws-role ] || fail "the cloud account is not a role: $account"

echo "== a Lambda workload with a table, a queue, a topic and a bucket plans"
post apps '{"id": "shop"}' >/dev/null || fail "could not create the application"
delta=$(post apps/shop/deltas '{"modules": {"add": {"order-worker": {
  "class": "aws-lambda",
  "spec": {"function": {"package": {"type": "zip", "runtime": "python3.12", "handler": "app.handler",
    "artifact": "s3://artifacts/order-worker.zip?versionId=v1"}}},
  "externals": {"orders": {"type": "dynamodb-table"}, "inbox": {"type": "sqs"}, "events": {"type": "sns-topic"},
    "files": {"type": "s3"}, "dns": {"type": "dns"}}
}}}}' | jq -r .id) || fail "could not create the delta"
generation=$(api apps/shop/envs/development | jq .generation) || fail "could not read the environment"
plan=$(post apps/shop/envs/development/plans "{\"delta_id\": \"$delta\", \"expected_generation\": $generation}") ||
  fail "the workload does not plan against the platform"
matched=$(jq -c '[.resources[] | [.descriptor, .definition]] | sort' <<<"$plan")
expected='[
  ["aws-policy.dynamodb-table#modules.order-worker.externals.orders","dynamodb-table-policy"],
  ["aws-policy.s3#modules.order-worker.externals.files","s3-policy"],
  ["aws-policy.sns-topic#modules.order-worker.externals.events","sns-topic-policy"],
  ["aws-policy.sqs#modules.order-worker.externals.inbox","sqs-policy"],
  ["base-env.default#base-env","base-env"],
  ["dns.default#modules.order-worker.externals.dns","dns"],
  ["dynamodb-table.default#modules.order-worker.externals.orders","dynamodb-table"],
  ["s3.default#modules.order-worker.externals.files","s3"],
  ["sns-topic.default#modules.order-worker.externals.events","sns-topic"],
  ["sqs.default#modules.order-worker.externals.inbox","sqs"],
  ["workload.aws-lambda#modules.order-worker","aws-lambda-workload"]
]'
[ "$matched" = "$(jq -c . <<<"$expected")" ] || fail "the plan matched: $matched"

echo "== a second plan changes nothing"
set +e
tofu plan -no-color -input=false -detailed-exitcode "${vars[@]}" >"$work/plan.log"
status=$?
set -e
[ "$status" -eq 0 ] || { cat "$work/plan.log" >&2; fail "the second plan wants changes (exit $status)"; }

echo "== tofu destroy"
tofu destroy -no-color -input=false -auto-approve "${vars[@]}" >/dev/null || fail "the platform did not destroy"
applying=
left=$(api resources/defs | jq length) || fail "could not list definitions"
[ "$left" = 0 ] || fail "definitions are left after destroy"

echo "== the database variant plans"
# The emulator has no RDS, so the variant is planned, not applied.
db_vars=("${vars[@]}" -var 'database={vpc_id="vpc-0123456789abcdef0",subnet_ids=["subnet-0aaaaaaaaaaaaaaaa","subnet-0bbbbbbbbbbbbbbbb"]}')
tofu plan -no-color -input=false "${db_vars[@]}" >"$work/db-plan.log" || { cat "$work/db-plan.log" >&2; fail "the database variant does not plan"; }
for address in 'aws_db_subnet_group.databases[0]' 'aws_security_group.functions[0]' 'aws_vpc_security_group_ingress_rule.databases[0]' \
  'aws_iam_role_policy.databases[0]' 'openporch_resource_definition.postgres[0]' 'openporch_resource_definition.lambda_vpc[0]'; do
  grep -qF "# $address will be created" "$work/db-plan.log" || { cat "$work/db-plan.log" >&2; fail "the database variant does not create $address"; }
done

if tofu plan -no-color -input=false "${db_vars[@]}" -var name_prefix=1a >"$work/db-plan.log" 2>&1; then
  fail "the database variant plans with a prefix RDS refuses"
fi
grep -qF "must start with a letter" "$work/db-plan.log" || { cat "$work/db-plan.log" >&2; fail "the database variant's prefix error"; }

echo "== the eks variant plans, and the server accepts its Kubernetes definitions"
# The emulator has no EKS, so the access entry is planned, not applied.
eks_vars=("${db_vars[@]}" -var 'eks={cluster_name="sandbox",security_group_id="sg-0123456789abcdef0",pod_identity_agent=true}')
tofu plan -no-color -input=false "${eks_vars[@]}" >"$work/eks-plan.log" || { cat "$work/eks-plan.log" >&2; fail "the eks variant does not plan"; }
for address in 'aws_iam_role_policy.eks[0]' 'aws_eks_access_entry.openporch[0]' 'aws_eks_access_policy_association.openporch[0]' \
  'aws_vpc_security_group_ingress_rule.eks_databases[0]' 'openporch_resource_definition.eks_cluster[0]' \
  'openporch_resource_definition.namespace[0]' 'openporch_resource_definition.kubernetes[0]' \
  'aws_eks_addon.pod_identity_agent[0]' 'openporch_resource_definition.service_account[0]' \
  'openporch_resource_definition.pod_role[0]'; do
  grep -qF "# $address will be created" "$work/eks-plan.log" || { cat "$work/eks-plan.log" >&2; fail "the eks variant does not create $address"; }
done
# The namespace, workload, ServiceAccount and pod role definitions need no
# EKS, so they are applied:
# the server checks their driver inputs when they are written. The cluster's
# definition waits for the access entry, so it is checked below.
applying=1
tofu apply -no-color -input=false -auto-approve "${eks_vars[@]}" \
  -target 'openporch_resource_definition_criteria.namespace[0]' \
  -target 'openporch_resource_definition_criteria.kubernetes[0]' \
  -target 'openporch_resource_definition_criteria.service_account[0]' \
  -target 'openporch_resource_definition_criteria.pod_role[0]' \
  -target 'openporch_cloud_account.aws' >"$work/eks-apply.log" 2>&1 ||
  { cat "$work/eks-apply.log" >&2; fail "the server refused the eks variant's Kubernetes definitions"; }
[ "$(api resources/defs/kubernetes-workload | jq -r .driver_type)" = openporch/kubernetes ] || fail "no kubernetes-workload definition"
pod_role=$(api resources/defs/eks-pod-role) || fail "no eks-pod-role definition"
[ "$(jq -r .driver_inputs.values.variables.policy_arns <<<"$pod_role")" = '${resources.workload>aws-policy.outputs.arn}' ] ||
  fail "the pod role does not list the workload's policies: $pod_role"
# The cluster's definition, as planned, is posted by hand: the server checks
# its inputs without calling EKS.
tofu plan -no-color -input=false -out "$work/eks.plan" "${eks_vars[@]}" >/dev/null || fail "the eks variant does not plan"
tofu show -json "$work/eks.plan" >"$work/eks-plan.json" || fail "could not read the eks plan"
cluster_def=$(jq -c '.resource_changes[]
  | select(.address == "openporch_resource_definition.eks_cluster[0]") | .change.after
  | {id, type, driver_type, driver_account, driver_inputs: {values: .driver_inputs}}' "$work/eks-plan.json") ||
  fail "could not find the cluster definition in the eks plan"
[ "$(jq -r .driver_inputs.values.name <<<"$cluster_def")" = sandbox ] || fail "the planned cluster definition: $cluster_def"
refusal=$(post resources/defs "$cluster_def") || fail "the server refused the planned cluster definition $cluster_def: $refusal"
curl -sf -X DELETE -H @"$work/auth" "$OPENPORCH_URL/orgs/acme/resources/defs/eks-cluster" >/dev/null ||
  fail "could not delete the posted cluster definition"
tofu destroy -no-color -input=false -auto-approve "${eks_vars[@]}" >/dev/null || fail "the eks variant did not destroy"
applying=
left=$(api resources/defs | jq length) || fail "could not list definitions"
[ "$left" = 0 ] || fail "the eks variant left definitions behind"

echo "== the aws-identity variant: no external ID, no host identity, no secret"
vars=(
  -var "credentials=aws-identity"
  -var "oidc_issuer_url=https://porch.example.com/oidc"
  -var "org=acme"
  -var "aws_region=${AWS_REGION:-us-east-1}"
)
applying=1
tofu apply -no-color -input=false -auto-approve "${vars[@]}" || fail "the aws-identity variant did not apply"
account=$(api resources/accounts/aws) || fail "could not read the cloud account"
[ "$(jq -r .type <<<"$account")" = aws-identity ] || fail "the cloud account is not an identity account: $account"
[ "$(jq -c '.config | keys' <<<"$account")" = '["region","role_arn"]' ] || fail "the identity account's configuration: $account"
[ "$(jq -c '.secret_refs // {}' <<<"$account")" = '{}' ] || fail "the identity account holds secrets: $account"
setup=$(api oidc/aws-identity/aws) || fail "could not read the account's setup"
role_arn=$(jq -r .config.role_arn <<<"$account")
[ "$(jq -r '.trust_policy.Statement[0].Condition.StringEquals["porch.example.com/oidc:sub"]' <<<"$setup")" = acme/aws ] ||
  fail "the setup's trust policy: $setup"
aws_account=$(cut -d: -f5 <<<"$role_arn")
[ "$(jq -r .provider_arn <<<"$setup")" = "arn:aws:iam::$aws_account:oidc-provider/porch.example.com/oidc" ] ||
  fail "the setup's identity provider: $setup"
set +e
tofu plan -no-color -input=false -detailed-exitcode "${vars[@]}" >"$work/plan.log"
status=$?
set -e
[ "$status" -eq 0 ] || { cat "$work/plan.log" >&2; fail "the aws-identity variant's second plan wants changes (exit $status)"; }
tofu destroy -no-color -input=false -auto-approve "${vars[@]}" >/dev/null || fail "the aws-identity variant did not destroy"
applying=
echo "== ok"
