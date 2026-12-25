# The openporch side: environment types, the cloud account, resource classes,
# and the definitions that say how each resource type is provisioned. Nothing
# here needs Kubernetes.
#
# openporch placeholders are written $${...} so OpenTofu does not interpolate
# them.

# Every organization has `development`.
resource "openporch_environment_type" "production" {
  id          = "production"
  description = "Production environments"
}

# With `aws-identity` the account holds no secret and no external ID: the
# server needs `public_url`, and the role trusts the subject `<org>/aws`.
resource "openporch_cloud_account" "aws" {
  id   = "aws"
  name = "AWS"
  type = var.credentials
  config = merge(
    {
      role_arn = aws_iam_role.openporch.arn
      region   = var.aws_region
    },
    { for k, v in { external_id = var.external_id } : k => v if !local.identity },
  )
  depends_on = [aws_iam_role_policy.openporch]
}

locals {
  module = { url = var.modules_source, rev = var.modules_rev }
  # Tags on everything a module creates, saying whose it is.
  tags = {
    "openporch:app"      = "$${context.app.id}"
    "openporch:env"      = "$${context.env.id}"
    "openporch:resource" = "$${context.res.id}"
  }
  # A table's name from the application, environment and resource ID, such
  # as `shop.dev.modules.api.externals.orders`. Application and environment IDs
  # have no dots, so the name is unique.
  table_name = "$${context.app.id}.$${context.env.id}.$${context.res.id}"
}

# --- Environments and workloads ---------------------------------------------

resource "openporch_resource_definition" "base_env" {
  id          = "base-env"
  type        = "base-env"
  driver_type = "openporch/none"
}

resource "openporch_resource_definition_criteria" "base_env" {
  resource_definition_id = openporch_resource_definition.base_env.id
}

resource "openporch_resource_class" "aws_lambda" {
  resource_type = "workload"
  id            = "aws-lambda"
  description   = "A function on AWS Lambda"
}

# `class: aws-lambda` workloads run as Lambda functions.
resource "openporch_resource_definition" "lambda" {
  id             = "aws-lambda-workload"
  name           = "Lambda function"
  type           = "workload"
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = "examples/modules/aws-lambda-workload" })
    variables = {
      app                  = "$${context.app.id}"
      env                  = "$${context.env.id}"
      iam_path             = local.iam_path
      permissions_boundary = aws_iam_policy.boundary.arn
      tags                 = local.tags
    }
  }
}

resource "openporch_resource_definition_criteria" "lambda" {
  resource_definition_id = openporch_resource_definition.lambda.id
  class                  = openporch_resource_class.aws_lambda.id
}

# With `database`, `class: aws-lambda-vpc` workloads run in its subnets, where
# they reach `postgres` resources.
resource "openporch_resource_class" "aws_lambda_vpc" {
  count         = local.databases ? 1 : 0
  resource_type = "workload"
  id            = "aws-lambda-vpc"
  description   = "A function on AWS Lambda, in the VPC of the platform's databases"
}

resource "openporch_resource_definition" "lambda_vpc" {
  count          = local.databases ? 1 : 0
  id             = "aws-lambda-vpc-workload"
  name           = "Lambda function in the VPC"
  type           = "workload"
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = "examples/modules/aws-lambda-workload" })
    variables = {
      app                  = "$${context.app.id}"
      env                  = "$${context.env.id}"
      iam_path             = local.iam_path
      permissions_boundary = aws_iam_policy.boundary.arn
      subnet_ids           = var.database.subnet_ids
      security_group_ids   = [aws_security_group.functions[0].id]
      tags                 = local.tags
    }
  }
  depends_on = [aws_iam_role_policy.databases]
}

resource "openporch_resource_definition_criteria" "lambda_vpc" {
  count                  = local.databases ? 1 : 0
  resource_definition_id = openporch_resource_definition.lambda_vpc[0].id
  class                  = openporch_resource_class.aws_lambda_vpc[0].id
}

# Workloads of the default class run nowhere: their resolved document is
# stored as their outputs, which suits trying a workload out.
resource "openporch_resource_definition" "workload_none" {
  id          = "workload-none"
  name        = "No runtime"
  type        = "workload"
  driver_type = "openporch/none"
}

resource "openporch_resource_definition_criteria" "workload_none" {
  resource_definition_id = openporch_resource_definition.workload_none.id
}

# --- Kubernetes ---------------------------------------------------------------

# With `eks`, `class: kubernetes` workloads run on the cluster, each
# environment in the namespace `<app>-<env>`. The cluster and namespace
# resources enter an environment's graph only through the workload
# definition's references, so environments without such workloads never see
# them.
resource "openporch_resource_class" "kubernetes" {
  count         = local.eks ? 1 : 0
  resource_type = "workload"
  id            = "kubernetes"
  description   = "Containers on the platform's EKS cluster"
}

# The cluster's endpoint, CA and a fresh token, minted with the platform's
# role before each use.
resource "openporch_resource_definition" "eks_cluster" {
  count          = local.eks ? 1 : 0
  id             = "eks-cluster"
  name           = "EKS cluster"
  type           = "k8s-cluster"
  driver_type    = "openporch/k8s-cluster-eks"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = merge(
    { name = var.eks.cluster_name, region = var.aws_region },
    { for k, v in { loadbalancer = try(var.eks.loadbalancer, null) } : k => v if v != null },
  )
  depends_on = [aws_iam_role_policy.eks, aws_eks_access_policy_association.openporch]
}

resource "openporch_resource_definition_criteria" "eks_cluster" {
  count                  = local.eks ? 1 : 0
  resource_definition_id = openporch_resource_definition.eks_cluster[0].id
}

# One namespace per application and environment. The workload driver creates
# it on first use and never deletes it.
resource "openporch_resource_definition" "namespace" {
  count       = local.eks ? 1 : 0
  id          = "k8s-namespace"
  name        = "Namespace per environment"
  type        = "k8s-namespace"
  driver_type = "openporch/template"
  driver_inputs = {
    templates = {
      outputs = "namespace: $${context.app.id}-$${context.env.id}"
    }
  }
}

resource "openporch_resource_definition_criteria" "namespace" {
  count                  = local.eks ? 1 : 0
  resource_definition_id = openporch_resource_definition.namespace[0].id
}

resource "openporch_resource_definition" "kubernetes" {
  count       = local.eks ? 1 : 0
  id          = "kubernetes-workload"
  name        = "Containers on EKS"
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
  # Each workload waits for its own ServiceAccount, which its pods run as.
  provision = {
    "k8s-service-account.default" = { is_dependent = true }
  }
}

resource "openporch_resource_definition_criteria" "kubernetes" {
  count                  = local.eks ? 1 : 0
  resource_definition_id = openporch_resource_definition.kubernetes[0].id
  class                  = openporch_resource_class.kubernetes[0].id
}

# The workload's ServiceAccount, named after the workload, which the workload
# driver applies in its namespace and sets on its pods. It reads the
# workload's role, so it comes after the role and its Pod Identity
# association: EKS gives pods credentials only if the association exists when
# they start.
resource "openporch_resource_definition" "service_account" {
  count       = local.eks ? 1 : 0
  id          = "k8s-service-account"
  name        = "ServiceAccount per workload"
  type        = "k8s-service-account"
  driver_type = "openporch/template"
  driver_inputs = {
    # `modules.<workload>`; the role's association names `<workload>`.
    workload = "$${context.res.id}"
    role     = "$${resources.aws-role.outputs.arn}"
    templates = {
      init      = "name: \"{{ driver.values.workload | replace('modules.', '') }}\""
      outputs   = "name: \"{{ init.name }}\""
      manifests = <<-YAML
        service-account:
          location: namespace
          data:
            apiVersion: v1
            kind: ServiceAccount
            metadata:
              name: "{{ init.name }}"
              annotations:
                openporch.dev/aws-role: "{{ driver.values.role }}"
        pod:
          location: pod
          data:
            serviceAccountName: "{{ init.name }}"
      YAML
    }
  }
}

resource "openporch_resource_definition_criteria" "service_account" {
  count                  = local.eks ? 1 : 0
  resource_definition_id = openporch_resource_definition.service_account[0].id
}

# The workload's IAM role, which EKS Pod Identity gives its pods, with the
# policies its tables, queues and buckets co-provision attached: the selector
# lists the ARN of every `aws-policy` the workload depends on.
resource "openporch_resource_definition" "pod_role" {
  count          = local.eks ? 1 : 0
  id             = "eks-pod-role"
  name           = "IAM role for a workload's pods"
  type           = "aws-role"
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = "examples/modules/eks-pod-role" })
    variables = {
      name                 = "${var.name_prefix}-$${context.res.guresid}"
      workload             = "$${context.res.id}"
      cluster_name         = "$${resources.k8s-cluster.outputs.name}"
      namespace            = "$${resources.k8s-namespace.outputs.namespace}"
      policy_arns          = "$${resources.workload>aws-policy.outputs.arn}"
      iam_path             = local.iam_path
      permissions_boundary = aws_iam_policy.boundary.arn
      tags                 = local.tags
    }
  }
  depends_on = [aws_iam_role_policy.eks]
}

resource "openporch_resource_definition_criteria" "pod_role" {
  count                  = local.eks ? 1 : 0
  resource_definition_id = openporch_resource_definition.pod_role[0].id
}

# --- Serverless dependencies ------------------------------------------------

# Each dependency co-provisions an `aws-policy` of a class named after its
# type, after the resource exists; the workloads that use it wait for the
# policy, whose ARN their execution role attaches.
resource "openporch_resource_class" "policy" {
  for_each      = toset(["dynamodb-table", "sqs", "sns-topic", "s3"])
  resource_type = "aws-policy"
  id            = each.key
  description   = "Access to a ${each.key} resource"
}

locals {
  dependencies = {
    dynamodb-table = {
      name          = "DynamoDB table"
      module        = "examples/modules/dynamodb-table"
      resource_name = local.table_name
      # The class is named, since a reference without one means the policy's
      # own class. These definitions provision the `default` class.
      policy_arn = { table_arn = "$${resources.dynamodb-table.default.outputs.arn}" }
    }
    sqs = {
      name   = "SQS queue"
      module = "examples/modules/sqs"
      # Queue names take no dots, and the readable name may be too long.
      resource_name = "${var.name_prefix}-$${context.res.guresid}"
      policy_arn    = { queue_arn = "$${resources.sqs.default.outputs.arn}" }
    }
    sns-topic = {
      name          = "SNS topic"
      module        = "examples/modules/sns-topic"
      resource_name = "${var.name_prefix}-$${context.res.guresid}"
      policy_arn    = { topic_arn = "$${resources.sns-topic.default.outputs.arn}" }
    }
    s3 = {
      name   = "S3 bucket"
      module = "examples/modules/s3"
      # Bucket names are unique across AWS.
      resource_name = "${var.name_prefix}-$${context.res.guresid}"
      policy_arn    = { bucket_arn = "$${resources.s3.default.outputs.arn}" }
    }
  }
}

resource "openporch_resource_definition" "dependency" {
  for_each       = local.dependencies
  id             = each.key
  name           = each.value.name
  type           = each.key
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = each.value.module })
    variables = {
      name = each.value.resource_name
      tags = local.tags
    }
  }
  provision = {
    "aws-policy.${each.key}" = { match_dependents = true }
  }
  depends_on = [openporch_resource_class.policy]
}

resource "openporch_resource_definition_criteria" "dependency" {
  for_each               = local.dependencies
  resource_definition_id = openporch_resource_definition.dependency[each.key].id
}

resource "openporch_resource_definition" "policy" {
  for_each       = local.dependencies
  id             = "${each.key}-policy"
  name           = "${each.value.name} access"
  type           = "aws-policy"
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = "${each.value.module}/policy" })
    variables = merge(each.value.policy_arn, {
      name     = "${var.name_prefix}-$${context.res.guresid}"
      iam_path = local.iam_path
      tags     = local.tags
    })
  }
}

resource "openporch_resource_definition_criteria" "policy" {
  for_each               = local.dependencies
  resource_definition_id = openporch_resource_definition.policy[each.key].id
  class                  = openporch_resource_class.policy[each.key].id
}

# --- PostgreSQL -------------------------------------------------------------

# With `database`, a `postgres` resource is its own RDS instance, named
# `<prefix>-<guresid>`, in the database subnets. Its `username` and `password`
# are secret outputs, which a workload reads as `$${resources.db.outputs.password}`.
resource "openporch_resource_definition" "postgres" {
  count          = local.databases ? 1 : 0
  id             = "postgres"
  name           = "PostgreSQL on RDS"
  type           = "postgres"
  driver_type    = "openporch/opentofu"
  driver_account = openporch_cloud_account.aws.id
  driver_inputs = {
    source = merge(local.module, { path = "examples/modules/postgres" })
    variables = {
      name               = "${var.name_prefix}-$${context.res.guresid}"
      subnet_group       = aws_db_subnet_group.databases[0].name
      security_group_ids = [aws_security_group.databases[0].id]
      tags               = local.tags
    }
  }
  depends_on = [aws_iam_role_policy.databases]
}

resource "openporch_resource_definition_criteria" "postgres" {
  count                  = local.databases ? 1 : 0
  resource_definition_id = openporch_resource_definition.postgres[0].id
}

# --- DNS --------------------------------------------------------------------

# A name per application and environment, reported by the echo driver; a real
# platform would create the record.
resource "openporch_resource_definition" "dns" {
  id          = "dns"
  type        = "dns"
  driver_type = "openporch/echo"
  driver_inputs = {
    host = "$${context.app.id}-$${context.env.id}.${var.dns_zone}"
  }
}

resource "openporch_resource_definition_criteria" "dns" {
  resource_definition_id = openporch_resource_definition.dns.id
}
