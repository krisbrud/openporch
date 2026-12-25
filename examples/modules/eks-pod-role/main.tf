# An `aws-role` for one Kubernetes workload on EKS: an IAM role that EKS Pod
# Identity gives the pods running as the workload's ServiceAccount, with the
# policies its dependencies' definitions co-provision attached, as a Lambda
# function's execution role has them.
#
# The definition passes the policies with a selector,
# `$${resources.workload>aws-policy.outputs.arn}`, and the cluster and
# namespace from the workload's own `k8s-cluster` and `k8s-namespace`. The
# association names the ServiceAccount after the workload. The ServiceAccount
# itself is a `k8s-service-account` resource that reads the role's `arn`, so
# it is applied only once the association exists: EKS gives pods credentials
# only when the association exists as they start.
#
# The cluster needs the EKS Pod Identity Agent add-on.

terraform {
  required_version = ">= 1.8"
  required_providers {
    aws = { source = "hashicorp/aws", version = ">= 6.0, < 7.0" }
  }
}

variable "name" {
  type        = string
  description = "The role name, unique in the account, such as `<prefix>-<guresid>`."

  validation {
    condition     = can(regex("^[A-Za-z0-9+=,.@_-]{1,64}$", var.name))
    error_message = "A role name has 1 to 64 letters, digits and `+=,.@_-`."
  }
}

variable "workload" {
  type        = string
  description = "The workload's resource ID, `modules.<workload>`, which names the ServiceAccount."

  validation {
    condition     = can(regex("^modules\\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$", var.workload))
    error_message = "`workload` is a workload's resource ID, `modules.<workload>`."
  }
}

variable "cluster_name" {
  type        = string
  description = "The EKS cluster, such as `$${resources.k8s-cluster.outputs.name}`."
}

variable "namespace" {
  type        = string
  description = "The workload's namespace, such as `$${resources.k8s-namespace.outputs.namespace}`."
}

variable "policy_arns" {
  type        = list(string)
  default     = []
  description = "The managed policies to attach, such as `$${resources.workload>aws-policy.outputs.arn}`."
}

variable "iam_path" {
  type        = string
  default     = "/"
  description = "The role's IAM path, such as `/openporch/`."

  validation {
    condition     = can(regex("^/([A-Za-z0-9+=,.@_-]+/)*$", var.iam_path))
    error_message = "An IAM path starts and ends with `/`."
  }
}

variable "permissions_boundary" {
  type        = string
  default     = null
  description = "The ARN of a managed policy that bounds the role, which a platform's role may be required to set."
}

variable "tags" {
  type    = map(string)
  default = {}
}

locals {
  service_account = trimprefix(var.workload, "modules.")
}

# Only EKS Pod Identity may assume the role, and only for pods of this
# cluster, namespace and ServiceAccount: Pod Identity tags each session with
# them, so an association elsewhere cannot use the role.
data "aws_iam_policy_document" "assume" {
  statement {
    actions = ["sts:AssumeRole", "sts:TagSession"]
    principals {
      type        = "Service"
      identifiers = ["pods.eks.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:RequestTag/eks-cluster-name"
      values   = [var.cluster_name]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:RequestTag/kubernetes-namespace"
      values   = [var.namespace]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:RequestTag/kubernetes-service-account"
      values   = [local.service_account]
    }
  }
}

resource "aws_iam_role" "this" {
  name                 = var.name
  path                 = var.iam_path
  assume_role_policy   = data.aws_iam_policy_document.assume.json
  permissions_boundary = var.permissions_boundary
  tags                 = var.tags
}

resource "aws_iam_role_policy_attachment" "this" {
  for_each   = toset(var.policy_arns)
  role       = aws_iam_role.this.name
  policy_arn = each.value
}

resource "aws_eks_pod_identity_association" "this" {
  cluster_name    = var.cluster_name
  namespace       = var.namespace
  service_account = local.service_account
  role_arn        = aws_iam_role.this.arn
  tags            = var.tags
}

output "arn" {
  value = aws_iam_role.this.arn
}

output "name" {
  value = aws_iam_role.this.name
}
