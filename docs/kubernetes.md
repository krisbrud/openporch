# Kubernetes

openporch runs container workloads on Kubernetes with the built-in
`openporch/kubernetes` driver. A platform gets there with three resource
definitions:

| Type | Says | Usually |
| --- | --- | --- |
| `k8s-cluster` | Which cluster, and how to reach it | `openporch/k8s-cluster-static` or `openporch/k8s-cluster-eks` |
| `k8s-namespace` | Which namespace an environment's workloads go into | `openporch/template`, such as `<app>-<env>` |
| `workload` for a class, such as `kubernetes` | That workloads of the class run on that cluster and namespace | `openporch/kubernetes` |

The workload definition references the outputs of the other two, which adds
them to the graph of every environment with a workload of the class. A
platform without such workloads, such as a serverless one, never sees them.
Nothing here creates a cluster: openporch deploys to clusters that exist.

This page shows each definition, for a static cluster and for EKS, and then
walks through deploying a workload to EKS. The drivers' own pages have every
input and output:

- [The Kubernetes cluster drivers](drivers/k8s-cluster.md)
- [The Kubernetes workload driver](drivers/kubernetes.md): what is rendered,
  how it is applied, readiness, manifests from resources, runtime status and
  removal

## Cluster definitions

### A static cluster

For a cluster whose address and credentials you have, such as kind, k3s or a
managed cluster with a long-lived service account token. The token is a
secret input, so it is written to openporch's secret store and never returned:

```hcl
resource "openporch_resource_definition" "cluster" {
  id          = "kind"
  type        = "k8s-cluster"
  driver_type = "openporch/k8s-cluster-static"
  driver_inputs = {
    name    = "kind"
    server  = "https://kind.example.internal:6443"
    ca_data = filebase64("kind-ca.crt")
  }
  driver_secrets = {
    token = var.kind_token
  }
}

resource "openporch_resource_definition_criteria" "cluster" {
  resource_definition_id = openporch_resource_definition.cluster.id
  env_type               = "development"
}
```

A client certificate and key (`client_cert`, `client_key`) can take the
token's place. The server must be `https://`. Each deployment checks that the
cluster accepts the credentials before anything is applied.

The cluster driver itself only checks that the token is accepted. The
workload driver uses the same token, so give it what that driver needs, and no
more:

- get on the workload's namespace, and create too unless you create the
  namespace yourself and set `adopt_namespace`;
- get, list, create, patch and delete on Deployments, CronJobs, Services,
  ConfigMaps and Secrets in it;
- get and list on Pods and Jobs, for readiness and the runtime status;
- the same rights on whatever objects your resources return as manifests,
  including cluster-scope rights for kinds listed in `cluster_kinds`.

The `edit` cluster role, bound in the namespace, covers the namespaced part.

### An EKS cluster

For EKS, openporch stores no credential for the cluster. It reaches the
cluster with the definition's cloud account and mints a token the way
`aws eks get-token` does, anew before each change, deletion and status read,
since a token lasts fifteen minutes:

```hcl
resource "openporch_resource_definition" "cluster" {
  id             = "eks-cluster"
  type           = "k8s-cluster"
  driver_type    = "openporch/k8s-cluster-eks"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    name   = "sandbox"
    region = "eu-north-1"
  }
}

resource "openporch_resource_definition_criteria" "cluster" {
  resource_definition_id = openporch_resource_definition.cluster.id
}
```

The cloud account's role needs `eks:DescribeCluster` on the cluster, and the
cluster must map the role to a Kubernetes identity, through an access entry
(authentication mode `API` or `API_AND_CONFIG_MAP`) or the `aws-auth` config
map:

```hcl
resource "aws_eks_access_entry" "openporch" {
  cluster_name  = "sandbox"
  principal_arn = aws_iam_role.openporch.arn
}

resource "aws_eks_access_policy_association" "openporch" {
  cluster_name  = "sandbox"
  principal_arn = aws_iam_role.openporch.arn
  policy_arn    = "arn:aws:eks::aws:cluster-access-policy/AmazonEKSClusterAdminPolicy"
  access_scope {
    type = "cluster"
  }
  depends_on = [aws_eks_access_entry.openporch]
}
```

Cluster scope is needed for openporch to create namespaces, and for
cluster-scoped manifests from resources. A platform that creates namespaces
itself can grant `AmazonEKSEditPolicy` on those namespaces instead, and set
`adopt_namespace` on the workload definition.

### The namespace

One namespace per application and environment, from the template driver:

```hcl
resource "openporch_resource_definition" "namespace" {
  id          = "k8s-namespace"
  type        = "k8s-namespace"
  driver_type = "openporch/template"
  driver_inputs = {
    templates = {
      outputs = "namespace: $${context.app.id}-$${context.env.id}"
    }
  }
}

resource "openporch_resource_definition_criteria" "namespace" {
  resource_definition_id = openporch_resource_definition.namespace.id
}
```

The workload driver creates the namespace on first use and records its UID.
It never deletes a namespace, also when the environment is deleted; delete it
yourself once nothing in it is needed.

### The workload definition

```hcl
resource "openporch_resource_class" "kubernetes" {
  resource_type = "workload"
  id            = "kubernetes"
}

resource "openporch_resource_definition" "kubernetes" {
  id          = "kubernetes-workload"
  type        = "workload"
  driver_type = "openporch/kubernetes"
  driver_inputs = {
    cluster   = "$${resources.k8s-cluster.outputs.name}"
    server    = "$${resources.k8s-cluster.outputs.server}"
    ca_data   = "$${resources.k8s-cluster.outputs.ca_data}"
    namespace = "$${resources.k8s-namespace.outputs.namespace}"
  }
  driver_secrets = {
    token = "$${resources.k8s-cluster.outputs.token}"
  }
}

resource "openporch_resource_definition_criteria" "kubernetes" {
  resource_definition_id = openporch_resource_definition.kubernetes.id
  class                  = openporch_resource_class.kubernetes.id
}
```

For a static cluster with a client certificate, pass `client_cert` and
`client_key` in `driver_secrets` instead of `token`. Placeholders are written
`$${...}` in HCL so that OpenTofu leaves them for openporch.

A workload opts in with its class:

```yaml
apiVersion: openporch.dev/v1
kind: Workload
metadata:
  name: web
  class: kubernetes
containers:
  web:
    image: nginx:1.27
service:
  ports:
    http: {port: 80, targetPort: 80}
```

A Score file gets the class from an overlay:

```yaml
apiVersion: openporch.dev/v1
kind: WorkloadOverlay
metadata:
  class: kubernetes
```

## Getting started on EKS

This walks through running [`examples/web-container`](../examples/web-container),
a web server with a PostgreSQL database and an S3 bucket, on an EKS cluster
you already have. It builds on the [getting-started guide](getting-started.md),
which sets up the server, `porch` and the provider; follow it up to applying
the platform.

You need:

- an EKS cluster in the platform's region whose authentication mode is `API`
  or `API_AND_CONFIG_MAP`, with nodes that use the cluster security group, as
  managed node groups do, and that can pull from Docker Hub;
- the EKS Pod Identity Agent on the cluster, which gives each workload's pods
  its IAM role: the `eks-pod-identity-agent` add-on, which the platform
  installs with `pod_identity_agent = true`, or EKS Auto Mode;
- Kubernetes access to it for yourself, to look at what runs;
- the cluster's VPC ID and subnets, in at least two availability zones, for
  the database.

1. **Apply the platform with `eks` and `database`.** In
   [`examples/aws-platform`](../examples/aws-platform), add both to your
   variables. The cluster security group is in the cluster's networking
   details, or `aws eks describe-cluster --name sandbox --query
   cluster.resourcesVpcConfig`:

   ```hcl
   eks = {
     cluster_name       = "sandbox"
     security_group_id  = "sg-0abc..."   # the cluster security group
     pod_identity_agent = true           # unless the cluster runs it already
   }
   database = {
     vpc_id     = "vpc-0abc..."           # the cluster's VPC
     subnet_ids = ["subnet-0aaa...", "subnet-0bbb..."]
   }
   ```

   Then run `tofu apply`. Besides the serverless platform, this gives the
   platform role `eks:DescribeCluster` and an access entry on the cluster, lets
   the cluster security group reach the databases, and creates the three
   definitions above. See
   [Kubernetes on EKS](../examples/aws-platform/README.md#kubernetes-on-eks).

2. **Create an application.** It starts with a `development` environment:

   ```sh
   porch create app shop --name Shop
   export OPENPORCH_APP=shop OPENPORCH_ENV=development
   ```

3. **Deploy the workload,** from `examples/web-container`:

   ```sh
   cd examples/web-container
   porch workload deploy -f workload.yaml --wait --timeout 45m
   ```

   The first deployment creates the RDS instance, which takes about ten
   minutes. Then it creates the namespace `shop-development` and applies a
   Deployment, a Service, a ConfigMap with the server's code and a Secret with
   the database's user name and password. It finishes once the pod is ready,
   which it is only after it has signed in to the database.
   `porch score deploy -f score.yaml --overlay overlay.yaml --wait --timeout 45m`
   deploys the same
   workload from its Score form.

4. **See how it runs.** openporch reads the Deployment and its pods live from
   the cluster:

   ```sh
   porch api get /orgs/<org>/apps/shop/envs/development/runtime
   ```

   The answer lists the workload's desired, ready and available replicas and
   each pod's phase. Reach the server itself through its Service:

   ```sh
   kubectl -n shop-development port-forward service/web-container 8080:80
   curl http://localhost:8080/
   ```

   It answers with its greeting, the bucket's name, `"database": "ok"` and
   `"storage": "ok"`, once it has written an object to the bucket with its own
   role.

5. **Clean up.** Delete the environment, acknowledging each deletion its
   preview lists, then the namespace, which openporch keeps:

   ```sh
   porch delete env development --preview
   porch delete env development --plan <id> --ack '...'   # as the preview prints
   kubectl delete namespace shop-development
   ```

   Deleting the database keeps a final snapshot, which is billed until you
   delete it.

## AWS access for pods

On EKS, each workload's pods can get an IAM role with the policies its
resources co-provision, as a Lambda function's execution role has them. The
[reference platform](../examples/aws-platform/README.md#kubernetes-on-eks) does
it with two more definitions:

- the workload definition co-provisions a `k8s-service-account` with
  `is_dependent`, so the workload waits for it. That resource returns a
  ServiceAccount named after the workload and sets it on the pod spec, as
  [manifests](drivers/kubernetes.md#manifests-from-resources);
- the ServiceAccount reads the `arn` of an `aws-role`, which
  [`examples/modules/eks-pod-role`](../examples/modules/eks-pod-role)
  provisions: a role that only EKS Pod Identity may assume, with a Pod
  Identity association for that ServiceAccount. Its definition lists the
  workload's policies with a selector:

```hcl
policy_arns = "$${resources.workload>aws-policy.outputs.arn}"
```

`${resources.<anchor>><type>[.<class>].outputs.<name>}` lists the output of
every `<type>` resource the anchor depends on directly; here the anchor is
the workload with the role's own ID (see
[selectors](api.md#selectors)). Since the ServiceAccount comes after the role
and its association, a pod has its credentials when it starts. The cluster
needs the EKS Pod Identity Agent. See
[AWS permissions](../examples/web-container/README.md#aws-permissions).

`just e2e-eks` runs these steps against a real cluster and checks each one;
see [docs/e2e.md](e2e.md#just-e2e-eks).
