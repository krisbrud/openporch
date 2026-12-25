# Applies the module with a mocked AWS provider, since the emulator CI uses has
# no EKS.

mock_provider "aws" {
  mock_data "aws_iam_policy_document" {
    defaults = {
      json = "{\"Version\":\"2012-10-17\",\"Statement\":[]}"
    }
  }
  mock_resource "aws_iam_role" {
    defaults = {
      arn = "arn:aws:iam::123456789012:role/openporch/openporch-test-role"
    }
  }
}

variables {
  name                 = "openporch-test-role"
  workload             = "modules.web"
  cluster_name         = "sandbox"
  namespace            = "shop-development"
  iam_path             = "/openporch/"
  permissions_boundary = "arn:aws:iam::123456789012:policy/openporch-boundary"
  policy_arns = [
    "arn:aws:iam::123456789012:policy/openporch/files",
    "arn:aws:iam::123456789012:policy/openporch/orders",
  ]
}

run "role" {
  assert {
    condition = (
      aws_iam_role.this.path == "/openporch/" &&
      aws_iam_role.this.permissions_boundary == "arn:aws:iam::123456789012:policy/openporch-boundary"
    )
    error_message = "The role lives under the platform's path, bounded."
  }
  assert {
    condition = (
      toset([for a in aws_iam_role_policy_attachment.this : a.policy_arn]) == toset(var.policy_arns)
    )
    error_message = "Every listed policy is attached."
  }
  assert {
    condition = (
      aws_eks_pod_identity_association.this.cluster_name == "sandbox" &&
      aws_eks_pod_identity_association.this.namespace == "shop-development" &&
      aws_eks_pod_identity_association.this.service_account == "web" &&
      aws_eks_pod_identity_association.this.role_arn == output.arn
    )
    error_message = "The association gives the role to the workload's ServiceAccount, named after the workload."
  }
}

run "no_policies" {
  variables {
    policy_arns = []
  }
  assert {
    condition     = length(aws_iam_role_policy_attachment.this) == 0
    error_message = "A workload that uses nothing gets a role with no policies."
  }
}

run "not_a_workload" {
  command = plan
  variables {
    workload = "modules.web.externals.db"
  }
  expect_failures = [var.workload]
}
