#!/bin/sh
# Temporary: reads Railway's public API docs and schema for a lane. Never lands.
set -u
out=railway-probe.txt
: > "$out"
q='query { a: __type(name: "ServiceInstanceUpdateInput") { inputFields { name description type { name kind ofType { name kind ofType { name } } } } } b: __type(name: "RegistryCredentialsInput") { inputFields { name type { name kind ofType { name } } } } c: __type(name: "ServiceSourceInput") { inputFields { name } } d: __type(name: "DeploymentStatus") { enumValues { name } } e: __type(name: "RestartPolicyType") { enumValues { name } } m: __type(name: "Mutation") { fields { name description args { name description type { name kind ofType { name } } } type { name kind ofType { name } } } } dq: __type(name: "Query") { fields { name args { name } } } dep: __type(name: "Deployment") { fields { name } } }'
body=$(printf '{"query": "%s"}' "$(printf '%s' "$q" | sed 's/"/\\"/g')")
echo "== introspection" >> "$out"
curl -sS -m 60 -X POST https://backboard.railway.com/graphql/v2 -H 'Content-Type: application/json' -d "$body" -w '\nhttp=%{http_code}\n' >> "$out" 2>&1
for p in reference/public-api guides/public-api integrations/api guides/manage-deployments reference/deployments; do
  echo "== docs $p" >> "$out"
  curl -sSL -m 60 "https://docs.railway.com/$p" -w '\nhttp=%{http_code}\n' 2>&1 | sed 's/<[^>]*>/\n/g' | grep -v '^[[:space:]]*$' | grep -iE -C3 'Project-Access-Token|Authorization|Bearer|project token|serviceInstanceDeploy|serviceInstanceUpdate|registryCredentials|http=' >> "$out"
done
exit 0
