#!/bin/sh
# Integration test for a relay image: integration/run.sh <image>
# Starts a fake ingress and several relays in a private Docker network, talks SMTP to them
# and compares the transcript with integration/expected.txt. UPDATE=1 rewrites expected.txt.
set -eu

IMAGE=$1
DIR=$(cd "$(dirname "$0")" && pwd)
RUBY_IMAGE=${RUBY_IMAGE:-ruby:4.0.10-alpine3.24}
NET=relay-test-$$
URL=http://ingress:8080/rails/action_mailbox/relay/inbound_emails
CONTAINERS="ingress relay relay-500 relay-badpw relay-down relay-flip relay-small relay-full"

cleanup() {
  for c in $CONTAINERS; do docker rm -f "$NET-$c" >/dev/null 2>&1 || true; done
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker network create "$NET" >/dev/null

docker run -d --name "$NET-ingress" --network "$NET" --network-alias ingress \
  -v "$DIR:/test:ro" "$RUBY_IMAGE" ruby /test/ingress.rb >/dev/null

relay() { # relay <name> <docker run options...>
  name=$1
  shift
  docker run -d --name "$NET-$name" --network "$NET" --network-alias "$name" --hostname smtp.test \
    -e INGRESS_PASSWORD=actionmailbox "$@" "$IMAGE" >/dev/null
}
relay relay -e URL=$URL
relay relay-500 -e URL=http://ingress:8080/status/500
relay relay-badpw -e URL=$URL -e INGRESS_PASSWORD=wrong
relay relay-down -e URL=http://ingress:9999/
relay relay-flip -e URL=http://ingress:8080/flip
relay relay-small -e URL=$URL -e MAX_MESSAGE_SIZE=1000 -e MAX_CONNECTIONS=1
relay relay-full -e URL=$URL --tmpfs /tmp:size=1200k

# configuration errors: exit code and message (log lines with a timestamp are skipped)
startup() { # startup <label> <docker run options...>
  label=$1
  shift
  id=$(docker run -d "$@" "$IMAGE")
  tries=0
  while [ "$(docker inspect -f '{{.State.Running}}' "$id")" = true ] && [ $tries -lt 20 ]; do
    sleep 0.5
    tries=$((tries + 1))
  done
  if [ "$(docker inspect -f '{{.State.Running}}' "$id")" = true ]; then
    printf '%s: still running after 10 s\n' "$label"
  else
    printf '%s: exit %s, %s\n' "$label" "$(docker inspect -f '{{.State.ExitCode}}' "$id")" \
      "$(docker logs "$id" 2>&1 | grep -v '^[0-9]\{4\}-' | head -n 1)"
  fi
  docker rm -f "$id" >/dev/null
}

# keep going after a failing step, so the diff shows everything that changed
actual=$(
  set +e
  docker run --rm --network "$NET" -v "$DIR:/test:ro" "$RUBY_IMAGE" ruby /test/smtp_test.rb
  startup "no URL"
  startup "no password" -e URL=$URL
  startup "URL without http" -e URL=ingress:8080/x -e INGRESS_PASSWORD=x
  startup "URL without host" -e URL=http:///x -e INGRESS_PASSWORD=x
  startup "MAX_PROCESSINGS=0" -e URL=$URL -e INGRESS_PASSWORD=x -e MAX_PROCESSINGS=0
  startup "MAX_MESSAGE_SIZE=1_000" -e URL=$URL -e INGRESS_PASSWORD=x -e MAX_MESSAGE_SIZE=1_000
  docker stop "$NET-relay" >/dev/null
  printf '%s\n' "docker stop: exit $(docker inspect -f '{{.State.ExitCode}}' "$NET-relay")"
)

if [ "${UPDATE:-}" = 1 ]; then
  printf '%s\n' "$actual" > "$DIR/expected.txt"
  echo "updated $DIR/expected.txt"
elif printf '%s\n' "$actual" | diff -u "$DIR/expected.txt" -; then
  echo "integration test passed: $IMAGE"
else
  echo "integration test FAILED: $IMAGE (diff above: - expected, + actual)"
  exit 1
fi
