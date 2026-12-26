#!/usr/bin/env bash
# Deploys one image, by digest, to the privatecrates service in the Railway environment of the job (dev or
# production), and fails unless the deployment reaches SUCCESS. Run by ci.yml's deploy-dev and deploy-production jobs
# from the repository's root checkout, on a push to the branch the environment deploys.
#
# Reads from the environment:
#   IMAGE                   ghcr.io/<owner>/<repo>@sha256:<digest>
#   RAILWAY_TOKEN           a Railway project token for the environment
#   RAILWAY_SERVICE_ID      the service
#   RAILWAY_ENVIRONMENT_ID  the environment
#   GHCR_PULL_USER          the account the pull token belongs to
#   GHCR_PULL_TOKEN         a GitHub token with read:packages, which Railway pulls the private image with
#   DEPLOY_ENVIRONMENT      the GitHub environment the job runs in, named in messages
#   GITHUB_SHA              the commit the image was built from
#   GITHUB_REF_NAME         the pushed branch; a newer commit on it deploys in its own run
# and railway.json's `deploy` settings, which Railway does not read from the repository once the source is an image.
#
# Railway's public API: https://docs.railway.com/integrations/api. A project token goes in the
# `Project-Access-Token` header, not `Authorization: Bearer`.
set -euo pipefail

api=https://backboard.railway.com/graphql/v2
root=$(cd "$(dirname "$0")/../.." && pwd)

: "${IMAGE:?IMAGE is not set}" "${RAILWAY_TOKEN:?RAILWAY_TOKEN is not set}"
: "${RAILWAY_SERVICE_ID:?RAILWAY_SERVICE_ID is not set}" "${RAILWAY_ENVIRONMENT_ID:?RAILWAY_ENVIRONMENT_ID is not set}"
: "${GHCR_PULL_USER:?GHCR_PULL_USER is not set}" "${GHCR_PULL_TOKEN:?GHCR_PULL_TOKEN is not set}"
: "${GITHUB_SHA:?GITHUB_SHA is not set}" "${GITHUB_STEP_SUMMARY:?GITHUB_STEP_SUMMARY is not set}"
: "${DEPLOY_ENVIRONMENT:?DEPLOY_ENVIRONMENT is not set}"
branch=${GITHUB_REF_NAME:?GITHUB_REF_NAME is not set}

if ! [[ $IMAGE =~ ^ghcr\.io/[^@]+@sha256:[0-9a-f]{64}$ ]]; then
  echo "::error::IMAGE is not an image by digest (ghcr.io/<repository>@sha256:<64 hex>): '$IMAGE'. Did the image job fail?"
  exit 1
fi

# A run that finishes after a newer push's run must not replace that newer deployment.
head=$(git ls-remote origin "refs/heads/$branch" | cut -f1)
if [[ -z $head ]]; then
  echo "::error::origin has no branch $branch"
  exit 1
fi
if [[ $head != "$GITHUB_SHA" ]]; then
  echo "::notice::$branch has moved past $GITHUB_SHA; the newer commit's run deploys it"
  echo "Not deployed: \`$branch\` has moved past \`$GITHUB_SHA\`." >>"$GITHUB_STEP_SUMMARY"
  exit 0
fi

# gql QUERY: posts QUERY with the variables JSON read from stdin, and prints the response's `data`. Fails, printing
# Railway's error messages and never the variables, on an HTTP status other than 200 or a non-empty `errors`. Its
# diagnostics go to stderr: its callers read stdout as JSON.
gql() {
  local response status
  response=$(mktemp)
  # The token reaches curl through a file descriptor, never its argument list.
  status=$(jq -c --arg query "$1" '{query: $query, variables: .}' |
    curl -sS --max-time 30 -o "$response" -w '%{http_code}' -X POST "$api" \
      -H @<(printf 'Project-Access-Token: %s\n' "$RAILWAY_TOKEN") \
      -H 'Content-Type: application/json' --data-binary @-)
  if [[ $status != 200 ]] || ! jq -e '(.errors // []) == [] and .data != null' "$response" >/dev/null; then
    echo "::error::Railway refused the request (HTTP $status)" >&2
    jq -r '(.errors // [])[] | "::error::Railway: " + .message' "$response" >&2 || true
    exit 1
  fi
  jq -c .data "$response"
}

ids=$(jq -n -c '{serviceId: env.RAILWAY_SERVICE_ID, environmentId: env.RAILWAY_ENVIRONMENT_ID}')

# The image, its pull credential and the deploy settings, in one update, so no deployment runs without them. The
# secrets reach jq through its environment and gql through a pipe, never an argument list.
settings='healthcheckPath, healthcheckTimeout, restartPolicyType, restartPolicyMaxRetries, drainingSeconds'
if ! jq -e ".deploy | {$settings} | all(.[]; . != null)" "$root/railway.json" >/dev/null; then
  echo "::error::railway.json's deploy lacks one of $settings"
  exit 1
fi
jq -c --argjson ids "$ids" "\$ids + {input: (.deploy | {
    source: {image: env.IMAGE},
    registryCredentials: {username: env.GHCR_PULL_USER, password: env.GHCR_PULL_TOKEN},
    $settings
  })}" "$root/railway.json" |
  gql 'mutation ($serviceId: String!, $environmentId: String!, $input: ServiceInstanceUpdateInput!) {
    serviceInstanceUpdate(serviceId: $serviceId, environmentId: $environmentId, input: $input) }' |
  jq -e '.serviceInstanceUpdate == true' >/dev/null

# No commitSha: the instance's source is now the image, and a commit would name a repository build.
deployment=$(gql 'mutation ($serviceId: String!, $environmentId: String!) {
    serviceInstanceDeployV2(serviceId: $serviceId, environmentId: $environmentId) }' <<<"$ids" |
  jq -er .serviceInstanceDeployV2)
echo "Railway deployment $deployment: $IMAGE"

# The job's timeout bounds the wait. Any state but the ones on the way to SUCCESS ends it as a failure.
while true; do
  status=$(jq -n -c --arg id "$deployment" '{id: $id}' |
    gql 'query ($id: String!) { deployment(id: $id) { status } }' | jq -er .deployment.status)
  case $status in
    SUCCESS) break ;;
    QUEUED | WAITING | INITIALIZING | BUILDING | DEPLOYING) sleep 10 ;;
    *)
      echo "::error::Railway did not deploy $IMAGE to $DEPLOY_ENVIRONMENT (status $status, deployment $deployment). If the deploy log says the image pull was refused, the registry credential (GHCR_PULL_TOKEN in the GitHub environment $DEPLOY_ENVIRONMENT) is missing or expired; see docs/deploy.md §6.1."
      exit 1
      ;;
  esac
done

echo "Deployed \`$IMAGE\` to $DEPLOY_ENVIRONMENT (Railway deployment \`$deployment\`)." >>"$GITHUB_STEP_SUMMARY"
