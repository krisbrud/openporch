# The Kubernetes workload driver

`openporch/kubernetes` runs container workloads on a Kubernetes cluster. A
`workload` definition for a class, such as `kubernetes`, uses it; workloads
whose `metadata.class` matches are rendered into Kubernetes objects and
applied to the cluster and namespace the definition's inputs name. It drives
`workload` resources only.

## Inputs

| Input | Kind | Required | Meaning |
| --- | --- | --- | --- |
| `server` | value | yes | The API server's `https://` URL, usually `${resources.k8s-cluster.outputs.server}` |
| `ca_data` | value | no | The server's CA, usually `${resources.k8s-cluster.outputs.ca_data}` |
| `cluster` | value | no | The cluster's name, used in outputs and footprints |
| `namespace` | value | yes | The namespace the workload goes into, such as `${resources.k8s-namespace.outputs.namespace}` |
| `adopt_namespace` | value | no | `true` to deploy into a namespace openporch did not create (see below) |
| `cluster_kinds` | value | no | The cluster-scoped kinds resources may return manifests of, each `<kind>` or `<apiVersion>/<kind>`, such as `rbac.authorization.k8s.io/v1/ClusterRole` |
| `timeout` | value | no | The call timeout, as for every driver |
| `token` | secret | one of | A bearer token, usually `${resources.k8s-cluster.outputs.token}` |
| `client_cert`, `client_key` | secret | one of | A client certificate and key |

Referencing the `k8s-cluster` and `k8s-namespace` outputs adds those resources
to the graph, so they are provisioned before the workload. Definitions are
checked when written: unknown inputs, a missing `server` or `namespace`, and
credentials other than a token or a certificate and key are refused.

```json
{
  "id": "kubernetes-workloads",
  "type": "workload",
  "driver_type": "openporch/kubernetes",
  "driver_inputs": {
    "values": {
      "cluster": "${resources.k8s-cluster.outputs.name}",
      "server": "${resources.k8s-cluster.outputs.server}",
      "ca_data": "${resources.k8s-cluster.outputs.ca_data}",
      "namespace": "${resources.k8s-namespace.outputs.namespace}"
    },
    "secrets": {"token": "${resources.k8s-cluster.outputs.token}"}
  },
  "criteria": [{"class": "kubernetes"}]
}
```

## What runs

The workload is rendered without cluster access (`crates/k8s`): a Deployment,
or a CronJob for a workload with exactly one schedule trigger; a Service when
it has ports; a ConfigMap for plain files; a Secret for secret variables and
files. Each object carries the labels `app.kubernetes.io/managed-by:
openporch`, `openporch.dev/app`, `openporch.dev/env` and
`openporch.dev/workload`.

Before a deployment changes anything, preflight refuses workloads the driver
cannot run: function workloads, queue, topic and stream triggers, more than one
schedule, a schedule beside HTTP or ports, and `target.kubernetes` fields
other than `replicas`, `pod.annotations`, `pod.labels`, `pod.nodeSelector`,
`service.type` and `service.annotations`. Privileged pods, host mounts and
service accounts cannot be requested.

## Applying

1. **Namespace.** A missing namespace is created with the openporch labels and
   its UID is recorded in the workload's cookie. An existing namespace is used
   as is only when the cookie records its UID, or the random ID the create
   request annotated it with (`openporch.dev/create-id`) when that request's
   answer was lost; labels are not proof, since anyone can set them. Any other existing namespace is refused unless the
   definition sets `adopt_namespace: true`; an adopted namespace is recorded
   as not owned. Until namespaces become a shared
   resource (task 9.3 part 2), a second workload in the same namespace adopts
   it.
2. **Server-side apply.** A missing object is created (`POST`), which fails
   rather than changes an object someone else made in the meantime; its
   fields are then recorded as applied by `openporch`. An existing object is
   applied with field manager `openporch` and without forcing conflicts, and
   only when it is the workload's: one the inventory records with the same
   UID.
   Each apply annotates its objects with a random ID
   (`openporch.dev/apply-id`) that the cookie keeps until it finishes, so a
   retry after a lost answer recognizes an object that apply made; labels
   and the field manager are not proof, since anyone can set them. An
   existing object of the same name that openporch did not create for the
   workload is refused rather than taken over. When another controller owns a
   field openporch sets, the apply fails with the API server's `409` message
   and changes nothing of the other controller's; resolve it by changing the
   other controller or the workload.
3. **Pruning.** Objects an earlier version applied that this one no longer
   renders, such as the Service after the ports were removed, are deleted. So
   are the objects left in the old namespace when the namespace changes; the
   old namespace stays (see Removal). Deletions are destructive, so the
   driver plans them (`Delete <namespace>/<kind>/<name>`) and the deployment
   needs a permit for that plan; updates and creations need none.
4. **Readiness.** With `deploy.status: available` (the default) a Deployment
   is ready once Kubernetes has observed the new generation and every desired
   replica is updated and available, and at least that many pods it selects
   are not being deleted and have all their containers running and ready
   (and no such pod is not), with the same
   pods and restart counts at two checks in a row, within `deploy.timeout`
   (default `5m`). The Deployment's status lags its pods, so a container that
   exits right after starting would otherwise count as available.
   A Deployment that does not get there fails with the reason and the first
   pod's last status, such as `container main waiting: CrashLoopBackOff`.
   With `deploy.status: deploy`, and for a CronJob, the workload is ready once
   applied.

The driver's cookie keeps the inventory: the cluster's API server, the
namespace, its UID, whether openporch owns it, and the kind, name and UID of
each applied object. A workload is not moved between clusters: when the
definition points at another API server, deploying, observing and removing
are refused until it points back, so the old objects are never lost track
of.

## Manifests from resources

Resources the workload depends on, directly or through other resources, can
return Kubernetes manifests, such as
the [template driver](template.md#manifests) does. The workload applies them
with its own objects, by each manifest's `location`:

| Location | What happens |
| --- | --- |
| `namespace` | The object is applied in the workload's namespace. One that names another namespace is refused |
| `cluster` | The object is applied at cluster scope, only when the definition's `cluster_kinds` permits its kind. Administrators write definitions, so that list is their policy |
| `container` | Merged into every container of the pod template |
| `volume` | Added to the pod's volumes |
| `pod` | Merged into the pod spec, such as `serviceAccountName` |

For example, a `k8s-service-account` resource returns a ServiceAccount for
`namespace` and `{serviceAccountName: <name>}` for `pod`: the ServiceAccount
is applied before the workload's own objects, and the pods use it.

A manifest may not be a Namespace (the namespace comes from the definition),
a Secret, or hold a secret value the resource's driver call saw, as written or
base64-encoded: the executor refuses those before any workload sees them,
since manifests are recorded like plain outputs. The check is a safeguard,
not a proof: a secret transformed some other way is not recognised, so
return secrets as secret outputs. A manifest that collides with an object the
workload renders, or with another manifest, is refused too. Plans list these
objects beside the workload's own.

### Shared objects

Several workloads can use the same resource, and each applies its objects.
The object is created once and labelled with the resource's GUResID
(annotation `openporch.dev/source`); an object of the same name without it
is someone else's and is not taken over. Each workload that uses the object
marks it with an annotation of its own, `consumers.openporch.dev/<hash>`,
written as field manager `openporch-consumer-<hash>`. When a workload is
removed or stops using the resource, it takes its mark off, and deletes the
object only when no other workload marks it, with preconditions on the
object's UID and version: a workload marking it meanwhile keeps it. A plan
lists such a release as a `Delete`, so it needs a permit, though the object
stays while another workload uses it.

Two cases need a person:

- An object belongs to the resource that made it. When that resource's ID
  changes, it gets a new GUResID, and its object of the same name is refused
  as another resource's. Rename the object in the manifest, or delete the
  old object once no workload uses it.
- The workload's record of an object lives in its cookie, which openporch
  keeps when a call returns. If the server stops while a call creates an
  object, the record can be lost; the object then stays, unmarked, with the
  resource's annotation, and the next deployment of a workload using the
  resource takes it up again.

## Outputs

| Output | Contents |
| --- | --- |
| `namespace` | The namespace |
| `cluster` | The `cluster` input, when given |
| `host` | With a Service: `<workload>.<namespace>.svc.cluster.local` |
| `url` | With a Service that has a TCP port: `http://<host>:<first TCP port>` |

## Runtime status

[`GET .../envs/{env}/runtime`](../api.md#active-resources) reads each workload
live from the cluster, with the inventory its cookie keeps: for a Deployment,
its desired `replicas` and its `updated`, `ready` and `available` ones, and
each pod's `phase`, readiness, restarts and, when it is not ready, why; for a
CronJob, its `schedule`, whether it is `suspended`, its `last_schedule` and
`last_successful` times, how many Jobs are `active`, and its five most recent
Jobs with their `outcome`. Before reading, as before every change and
removal, the cluster resource is observed for a current token, so an EKS
token that expired since the deployment is replaced for the call; nothing is
stored (see [the EKS cluster driver](k8s-cluster.md#openporchk8s-cluster-eks)).

## Removal

Removing the workload deletes the objects in its inventory, each only if it
still has the recorded UID, with its dependents (ReplicaSets, pods, Jobs)
deleted in the background. Objects an apply stopped at its deadline made
before it could record them carry that apply's ID, which the cookie keeps,
and are deleted too. Without an inventory, openporch has no record of
applying anything, so it deletes nothing and logs the objects that carry the
workload's labels for a person to remove.

The namespace stays, also when openporch created it, and the run log says
so. Deleting a namespace deletes everything in it, and whether it is empty
cannot be checked atomically: an object another workload or person creates
between the check and the deletion would be deleted with it. Delete the
namespace yourself once nothing in it is needed. Deleting the environment
removes every workload the same way, and the namespace stays.

Objects from resources are released as described under
[shared objects](#shared-objects): deleted once no workload uses them.

## Testing

`just test-k8s` runs the ignored tests in `crates/drivers/src/k8s` against the
current kubeconfig context; the "Kubernetes drivers against kind" CI job runs
them on kind. They cover apply, idempotent re-apply, a field conflict, pruning
with a permit, a CronJob, a crash-looping container, adoption, removal of
the workload, which keeps its namespace, and a ServiceAccount and a
ClusterRole from a resource shared by two workloads. With `OPENPORCH_TEST_K8S_PODS=0` they skip what
needs running pods, for an API server without nodes.
