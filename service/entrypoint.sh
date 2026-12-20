#!/bin/sh
# Waits until the operator provides the configuration, then runs the service.
set -eu
config=/etc/release-pinner/config.yaml
trap 'exit 0' INT TERM
while [ ! -f "$config" ]; do
  echo "waiting for $config: upload it in the package's setup wizard or File Manager" >&2
  sleep 60 &
  wait $!
done
exec release-pinner-service "$config"
