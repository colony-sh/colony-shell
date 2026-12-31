#!/usr/bin/env bash
# Build localhost/colony-run:latest from binaries already built on Ubuntu, for tests in CI.
# For real use, scripts/build-run-image.sh makes it with the compilers a project needs.
#
# Usage: scripts/build-test-image.sh <directory with colony and colony-events>
set -euo pipefail

podman build -q --network host -t localhost/colony-run:latest -f - "$1" <<'IMAGE'
FROM docker.io/library/ubuntu:24.04
RUN mkdir /work && apt-get update -qq && apt-get install -y -qq git python3 ca-certificates libssl3t64 >/dev/null
COPY colony colony-events /usr/local/bin/
WORKDIR /work
CMD ["sleep", "infinity"]
IMAGE
podman run --rm localhost/colony-run:latest colony -c 'echo colony runs in the image'
