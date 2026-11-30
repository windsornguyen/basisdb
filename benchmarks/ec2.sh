#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Launch or terminate the EC2 instance the benchmarks run on. Run it from a
# workstation with AWS credentials; it prints the instance's id and address.
#
#   $1   launch or terminate.
#   $2   For terminate, the instance id that launch printed.
#   AWS_PROFILE  The profile of the account to run in.
#   AWS_REGION   The region, us-east-1 for the published results.
#   BENCH_KEY    For launch, the public SSH key file to log in with.
set -euo pipefail

: "${AWS_PROFILE:?set AWS_PROFILE to the account the instance runs in}"
: "${AWS_REGION:?set AWS_REGION to the region the instance runs in}"

readonly ACTION=$1
# Local NVMe, so a commit's fsync costs what the disk costs, not EBS.
readonly INSTANCE_TYPE=i4i.4xlarge
# Canonical's current Ubuntu 24.04 image, named by its public SSM parameter.
readonly AMI_PARAMETER=/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id
readonly NAME=basisdb-bench
# The instance tags, in the shorthand run-instances takes.
readonly TAGS="{Key=Name,Value=$NAME},{Key=owner,Value=claude}"

# Print this workstation's public address, the only one SSH is opened to.
my_address() {
  curl -fsS https://checkip.amazonaws.com
}

# Create the key pair and security group the first time, then start the
# instance and wait until it runs.
launch() {
  : "${BENCH_KEY:?set BENCH_KEY to the public SSH key file}"
  if ! aws ec2 describe-key-pairs --key-names "$NAME" > /dev/null 2>&1; then
    aws ec2 import-key-pair --key-name "$NAME" --public-key-material "fileb://$BENCH_KEY" > /dev/null
  fi
  local group
  group=$(aws ec2 describe-security-groups --filters "Name=group-name,Values=$NAME" \
    --query 'SecurityGroups[0].GroupId' --output text)
  if [[ "$group" == None ]]; then
    group=$(aws ec2 create-security-group --group-name "$NAME" --description "SSH to the benchmark host" \
      --query GroupId --output text)
    aws ec2 authorize-security-group-ingress --group-id "$group" --protocol tcp --port 22 \
      --cidr "$(my_address)/32" > /dev/null
  fi
  local ami instance
  ami=$(aws ssm get-parameter --name "$AMI_PARAMETER" --query Parameter.Value --output text)
  instance=$(aws ec2 run-instances --image-id "$ami" --instance-type "$INSTANCE_TYPE" --key-name "$NAME" \
    --security-group-ids "$group" \
    --block-device-mappings 'DeviceName=/dev/sda1,Ebs={VolumeSize=60,VolumeType=gp3}' \
    --tag-specifications "ResourceType=instance,Tags=[$TAGS]" \
    --query 'Instances[0].InstanceId' --output text)
  aws ec2 wait instance-running --instance-ids "$instance"
  printf '%s %s %s\n' "$instance" "$ami" "$(aws ec2 describe-instances --instance-ids "$instance" \
    --query 'Reservations[0].Instances[0].PublicIpAddress' --output text)"
}

# Terminate the instance and wait until it is gone.
terminate() {
  local instance=$1
  aws ec2 terminate-instances --instance-ids "$instance" > /dev/null
  aws ec2 wait instance-terminated --instance-ids "$instance"
  aws ec2 describe-instances --instance-ids "$instance" \
    --query 'Reservations[0].Instances[0].[InstanceId,State.Name]' --output text
}

case $ACTION in
  launch) launch ;;
  terminate) terminate "$2" ;;
  *)
    printf 'error: unknown action %s; use launch or terminate\n' "$ACTION" >&2
    exit 1
    ;;
esac
