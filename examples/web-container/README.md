# Web container on Kubernetes

A web server in a container with a PostgreSQL database and an S3 bucket, run
on the EKS cluster of the [AWS platform](../aws-platform#kubernetes-on-eks)
with class `kubernetes`. It is the reference example of a Kubernetes workload,
in both forms openporch reads:

- [`workload.yaml`](workload.yaml), openporch's own workload document;
- [`score.yaml`](score.yaml), the same workload as a Score file, with
  [`overlay.yaml`](overlay.yaml) adding the class, which Score has no field
  for.

The container runs the stock `python:3.13-alpine` image, so nothing needs
building. Its program, [`app/server.py`](app/server.py), is mounted as a file:
`files./app/server.py.source` names it, and `porch` reads it into the file's
`content` before it sends the document, since the server never reads local
files. `noExpand: true` keeps placeholders from being looked for in it. A
`source` can name any file you can read, relative to the document; its
content goes to the server and into a ConfigMap, so never point one at a
secret.
The server uses the Python standard library alone and answers:

| Path | Answer |
| --- | --- |
| `/` | `{"greeting", "bucket", "database"}`: the bucket's name, and `ok` once it signs in to the database, or why it cannot |
| `/health` | `200` once it signs in to the database, `503` until then |

The readiness probe calls `/health`, so a deployment succeeds only once the pod
has signed in to its database with the credentials openporch passed it.

## What it gets

| Resource | Type | On the platform |
| --- | --- | --- |
| `db` | `postgres` | An RDS instance in the platform's `database` VPC. The pod gets `PGHOST`, `PGPORT`, `PGDATABASE`, `PGUSER` and `PGPASSWORD`; the user name and password are secret outputs, so they reach the pod through a Kubernetes Secret |
| `files` | `s3` | A bucket named `<prefix>-<GUResID>`, as `BUCKET` |

The workload's definition also brings in the cluster and the environment's
namespace, `<app>-<env>`, so the graph of an environment it runs in looks like
this:

```text
workload.kubernetes#modules.web-container
├── k8s-cluster.default#k8s-cluster            (EKS: endpoint, CA, a fresh token)
├── k8s-namespace.default#k8s-namespace        (<app>-<env>)
├── postgres.default#modules.web-container.externals.db
├── s3.default#modules.web-container.externals.files
├── aws-policy.s3#modules.web-container.externals.files
└── k8s-service-account.default#modules.web-container   (ServiceAccount web-container)
    └── aws-role.default#modules.web-container          (IAM role, Pod Identity association)
```

### AWS permissions

The bucket's access policy is co-provisioned, as for a Lambda function. The
workload gets its own IAM role, `aws-role`, with every such policy attached:
the platform's role definition lists them with the selector
`${resources.workload>aws-policy.outputs.arn}`. EKS Pod Identity gives the role
to pods that run as the ServiceAccount `web-container`, which the
`k8s-service-account` resource adds to the namespace and to the pod spec. It
comes after the role and its association, since EKS gives a pod credentials
only if the association exists when the pod starts.

The server writes `openporch-check/<pod name>.txt` to the bucket and reads it back with
those credentials, signing the requests itself, and its readiness probe
passes only when that works and the database accepts the sign-in. The cluster
needs the EKS Pod Identity Agent: the `eks-pod-identity-agent` add-on, which
the platform installs with `eks.pod_identity_agent = true`, or EKS Auto Mode.

## Deploy

On a platform applied with `eks` and `database` set, from this directory:

```sh
porch workload deploy -f workload.yaml --wait --timeout 45m
# or the same workload from its Score form:
porch score deploy -f score.yaml --overlay overlay.yaml --wait --timeout 45m
```

The first deployment creates the RDS instance, which takes about ten minutes,
before the workload. Read how it runs with
`porch api get /orgs/<org>/apps/<app>/envs/<env>/runtime`, and reach it
through the Service:

```sh
kubectl -n <app>-<env> port-forward service/web-container 8080:80
curl http://localhost:8080/
```

Deleting the environment deletes the workload's objects, the bucket and the
instance, which leaves a final snapshot. The namespace stays: delete it
yourself once nothing in it is needed.

`just e2e-eks` deploys this example to a real cluster and checks all of the
above; see [docs/e2e.md](../../docs/e2e.md#just-e2e-eks).
