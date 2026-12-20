#!/usr/bin/env bash
# Sets up a package repository to pin its releases: creates the protected
# ipfs-pin environment with you as a required reviewer, and asks for the
# variables PINNER_URL and PINNER_AUDIENCE and the secrets TS_OAUTH_CLIENT_ID
# and TS_OAUTH_SECRET. Rerun it to change a value; Enter keeps the current one.
#
# Usage: setup-repository.sh [OWNER/NAME] [ENVIRONMENT]
# Defaults: the repository in the current directory, and ipfs-pin.
# Needs the GitHub CLI (gh), signed in with admin access to the repository.

set -euo pipefail

repo=${1:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}
env=${2:-ipfs-pin}

me=$(gh api user --jq '{id, login}')
my_id=$(jq -r .id <<<"$me")
echo "Setting up $repo, environment $env, with $(jq -r .login <<<"$me") as a required reviewer."

# Adds you to the environment's reviewers and keeps its other reviewers,
# wait timer and deployment branch policy, because this API replaces them.
# gh prints the 404 body on stdout, so replace it rather than append to it.
current=$(gh api "repos/$repo/environments/$env" 2>/dev/null) || current='{}'
jq --argjson me "$my_id" '{
  wait_timer: ((.protection_rules // []) | map(select(.type == "wait_timer"))[0].wait_timer // 0),
  prevent_self_review: ((.protection_rules // []) | map(select(.type == "required_reviewers"))[0].prevent_self_review // false),
  reviewers: (((.protection_rules // []) | map(select(.type == "required_reviewers"))[0].reviewers // [])
    | map({type, id: .reviewer.id}) + [{type: "User", id: $me}] | unique),
  deployment_branch_policy: .deployment_branch_policy
}' <<<"$current" | gh api -X PUT "repos/$repo/environments/$env" --input - >/dev/null

ask_variable() {
  local name=$1 help=$2 current value
  current=$(gh variable get "$name" --env "$env" --repo "$repo" 2>/dev/null || true)
  read -rp "$name, $help${current:+ [$current]}: " value
  value=${value:-$current}
  if [ -z "$value" ]; then
    echo "$name is required." >&2
    exit 1
  fi
  if [ "$name" = PINNER_URL ] && [[ "$value" != https://* ]]; then
    echo "PINNER_URL must start with https://." >&2
    exit 1
  fi
  [ "$value" = "$current" ] || gh variable set "$name" --env "$env" --repo "$repo" --body "$value"
}

ask_secret() {
  local name=$1 help=$2 answer
  if [ "$(gh secret list --env "$env" --repo "$repo" --json name --jq "any(.[]; .name == \"$name\")")" = true ]; then
    read -rp "$name is set. Replace it? [y/N] " answer
    [[ "$answer" =~ ^[Yy] ]] || return 0
  fi
  echo "$name, $help"
  gh secret set "$name" --env "$env" --repo "$repo"
}

ask_variable PINNER_URL "the service's HTTPS URL, such as https://<machine>.<tailnet>.ts.net:8443"
ask_variable PINNER_AUDIENCE "the audience in the service's configuration"
ask_secret TS_OAUTH_CLIENT_ID "the ID of the Tailscale OAuth client for tag:ci"
ask_secret TS_OAUTH_SECRET "that client's secret"

echo
echo "Done. Give the pinning service operator the repository ID for its package rule:"
echo "  repository: $repo"
echo "  repository_id: $(gh api "repos/$repo" --jq .id)"
