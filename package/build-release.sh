#!/usr/bin/env bash
# Run from package/ in CI and on package tags.
set -euo pipefail

name=release-pinner.public.dappnode.eth
version=$(jq -er .version dappnode_package.json)
if [[ ${1-v$version} != "v$version" || $(jq -r .name dappnode_package.json) != "$name" ]]; then
  echo "Expected $name at tag v$version" >&2
  exit 1
fi
if [[ $(docker compose config --images) != "$name:$version" ]]; then
  echo "Expected Compose image $name:$version" >&2
  exit 1
fi

npx --yes @dappnode/dappnodesdk@0.3.57 build --skip_upload
cd "build_${name}_${version}"
files=(avatar.png dappnode_package.json docker-compose.yml setup-wizard.json "${name}_${version}_linux-amd64.txz")
diff -u <(printf '%s\n' "${files[@]}" | sort) <(ls -1A | sort)
for file in "${files[@]}"; do
  [[ -s $file ]] || { echo "Empty asset: $file" >&2; exit 1; }
done
