#!/usr/bin/env bash
# Finds the server image CI built from dev for the pushed commit, and prints it by digest, as `image=<ref>@<digest>`,
# to $GITHUB_OUTPUT, once its build-provenance attestation shows ci.yml built it on refs/heads/dev from exactly this
# commit. Fails, printing no token, when there is no such image. Run by ci.yml's deploy-production job before
# deploy-image.sh.
#
# Reads from the environment:
#   GH_TOKEN             the job's GITHUB_TOKEN, with packages: read and attestations: read
#   GITHUB_ACTOR         the account the token logs in to ghcr.io as
#   GITHUB_REPOSITORY    <owner>/<repo>; the image is ghcr.io/<owner>/<repo>, tagged by commit
#   GITHUB_SHA           the pushed commit
#   GITHUB_OUTPUT        the step's outputs file
set -euo pipefail

: "${GH_TOKEN:?GH_TOKEN is not set}" "${GITHUB_ACTOR:?GITHUB_ACTOR is not set}"
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}" "${GITHUB_SHA:?GITHUB_SHA is not set}"
: "${GITHUB_OUTPUT:?GITHUB_OUTPUT is not set}"

repository=ghcr.io/$GITHUB_REPOSITORY

printf '%s' "$GH_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
trap 'docker logout ghcr.io' EXIT

# The tag only finds the image; the attestation's commit decides whether it is this commit's.
if ! digest=$(docker buildx imagetools inspect "$repository:$GITHUB_SHA" --format '{{json .Manifest}}' | jq -er .digest); then
  echo "::error::Could not resolve $repository:$GITHUB_SHA to a digest (no image tagged with it, or the registry refused the job's token; see the error above). Promote only a dev commit whose job \"Server image (build, push, attest)\" passed (docs/deploy.md §10)."
  exit 1
fi
if ! [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo "::error::$repository:$GITHUB_SHA resolved to '$digest', not a sha256 digest; not deployed."
  exit 1
fi

if ! gh attestation verify "oci://$repository@$digest" \
  --repo "$GITHUB_REPOSITORY" \
  --signer-workflow "$GITHUB_REPOSITORY/.github/workflows/ci.yml" \
  --source-ref refs/heads/dev \
  --source-digest "$GITHUB_SHA"; then
  echo "::error::The image $repository@$digest has no build-provenance attestation from ci.yml on refs/heads/dev for commit $GITHUB_SHA; not deployed."
  exit 1
fi

echo "image=$repository@$digest" >>"$GITHUB_OUTPUT"
echo "Found \`$repository@$digest\`, attested as built by ci.yml on dev from \`$GITHUB_SHA\`."
