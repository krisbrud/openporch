# Kubernetes workloads on an existing EKS cluster, when `eks` names one:
# workloads of the `kubernetes` class run there, each environment in its own
# namespace, through the built-in `openporch/kubernetes` driver. Nothing here
# creates or changes the cluster itself, which must be in `aws_region` and
# accept access entries (authentication mode `API` or `API_AND_CONFIG_MAP`).

locals {
  eks = var.eks != null
}

# The platform's role may read the cluster's endpoint and CA, and mint a token
# for it; no credential for the cluster is stored in openporch.
data "aws_iam_policy_document" "eks" {
  count = local.eks ? 1 : 0
  statement {
    sid       = "DescribeCluster"
    actions   = ["eks:DescribeCluster"]
    resources = ["${local.arn}:eks:${var.aws_region}:${local.account}:cluster/${var.eks.cluster_name}"]
  }
  # Each workload's role reaches its pods through a Pod Identity association
  # on this cluster (examples/modules/eks-pod-role).
  statement {
    sid = "PodIdentityAssociations"
    actions = [
      "eks:CreatePodIdentityAssociation", "eks:DescribePodIdentityAssociation", "eks:UpdatePodIdentityAssociation",
      "eks:DeletePodIdentityAssociation", "eks:ListPodIdentityAssociations", "eks:TagResource", "eks:UntagResource",
    ]
    resources = [
      "${local.arn}:eks:${var.aws_region}:${local.account}:cluster/${var.eks.cluster_name}",
      "${local.arn}:eks:${var.aws_region}:${local.account}:podidentityassociation/${var.eks.cluster_name}/*",
    ]
  }
  statement {
    sid       = "PassRolesToPods"
    actions   = ["iam:PassRole"]
    resources = [local.roles]
    condition {
      test     = "StringEquals"
      variable = "iam:PassedToService"
      values   = ["pods.eks.amazonaws.com"]
    }
  }
}

resource "aws_iam_role_policy" "eks" {
  count  = local.eks ? 1 : 0
  name   = "openporch-eks"
  role   = aws_iam_role.openporch.id
  policy = data.aws_iam_policy_document.eks[0].json
}

# Inside the cluster, the role is a cluster administrator: openporch creates
# each environment's namespace and, for resources that return them,
# cluster-scoped objects. A platform that does neither can grant less, such
# as `AmazonEKSEditPolicy` on namespaces it creates beforehand.
resource "aws_eks_access_entry" "openporch" {
  count         = local.eks ? 1 : 0
  cluster_name  = var.eks.cluster_name
  principal_arn = aws_iam_role.openporch.arn
}

resource "aws_eks_access_policy_association" "openporch" {
  count         = local.eks ? 1 : 0
  cluster_name  = var.eks.cluster_name
  principal_arn = aws_iam_role.openporch.arn
  policy_arn    = "${local.arn}:eks::aws:cluster-access-policy/AmazonEKSClusterAdminPolicy"
  access_scope {
    type = "cluster"
  }
  depends_on = [aws_eks_access_entry.openporch]
}

# EKS Pod Identity gives each workload's pods its role through this add-on.
# A cluster that runs it already, or runs EKS Auto Mode, leaves
# `pod_identity_agent` unset.
resource "aws_eks_addon" "pod_identity_agent" {
  count        = local.eks && try(var.eks.pod_identity_agent, false) ? 1 : 0
  cluster_name = var.eks.cluster_name
  addon_name   = "eks-pod-identity-agent"
}

# With `database` too, pods reach the PostgreSQL instances from the cluster's
# security group, which EKS gives its managed nodes; the database VPC must be
# the cluster's.
resource "aws_vpc_security_group_ingress_rule" "eks_databases" {
  count                        = local.eks && local.databases && try(var.eks.security_group_id, null) != null ? 1 : 0
  security_group_id            = aws_security_group.databases[0].id
  referenced_security_group_id = var.eks.security_group_id
  ip_protocol                  = "tcp"
  from_port                    = 5432
  to_port                      = 5432
  description                  = "PostgreSQL from pods on the EKS cluster"
}
