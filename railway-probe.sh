#!/bin/sh
# Temporary: reads Railway's public API docs and schema for a lane. Never lands.
set -u
out=railway-probe.txt
: > "$out"
q='query { p: __type(name: "EnvironmentConfig") { kind name description inputFields { name } } s: __type(name: "ServiceInstance") { fields { name } } m: __type(name: "Mutation") { fields { name description args { name description type { name kind ofType { name kind } } } } } }'
body=$(printf '{"query": "%s"}' "$(printf '%s' "$q" | sed 's/"/\\"/g')")
echo "== introspection" >> "$out"
curl -sS -m 60 -X POST https://backboard.railway.com/graphql/v2 -H 'Content-Type: application/json' -d "$body" | tr '{' '\n' | grep -E -A12 '"name":"(environmentPatchCommit|environmentStageChanges|serviceInstanceUpdate|serviceInstanceDeployV2)"' >> "$out" 2>&1
curl -sS -m 60 -X POST https://backboard.railway.com/graphql/v2 -H 'Content-Type: application/json' -d "$body" | tr '{' '\n' | grep -E -A4 '"p":|EnvironmentConfig' >> "$out" 2>&1
for p in integrations/api/manage-services integrations/api/manage-deployments integrations/api/manage-environments guides/manage-services guides/manage-deployments guides/manage-environments integrations/api/api-cookbook guides/api-cookbook reference/environments guides/environments; do
  echo "== docs $p" >> "$out"
  curl -sSL -m 60 "https://docs.railway.com/$p" -w '\nhttp=%{http_code}\n' 2>&1 | sed 's/<[^>]*>/\n/g' | grep -v '^[[:space:]]*$' | grep -v '"@type"' | grep -iE -B4 -A14 'serviceInstanceUpdate|environmentPatchCommit|registryCredentials|serviceInstanceDeploy|all environments|fork|http=' >> "$out"
done
exit 0
