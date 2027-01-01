#!/usr/bin/env bash
set -euo pipefail
image="${1:-chaos-tproxy-lifecycle-test}"
results="${2:-$(mktemp -d)}"
mkdir -p "$results"
: > "$results/results.tsv"
network="chaos-tproxy-lifecycle-$$"
backend="${network}-backend"
current=""
firewall="${TPROXY_TEST_BACKEND:-nft}"
case "$firewall" in
    nft|legacy) ;;
    *) printf 'Unknown TPROXY_TEST_BACKEND: %s\n' "$firewall" >&2; exit 1 ;;
esac
cases=$(docker run --rm --workdir /tests -e "TPROXY_TEST_BACKEND=$firewall" "$image" -c '
import unittest
from test_lifecycle import LifecycleTests
for name in unittest.defaultTestLoader.getTestCaseNames(LifecycleTests):
    if not getattr(getattr(LifecycleTests, name), "__unittest_skip__", False):
        print(name)
')
if [ -z "$cases" ]; then
    printf 'No lifecycle tests found in %s\n' "$image" >&2
    exit 1
fi
cleanup() {
    if [ -n "$current" ]; then docker rm -f "$current" >/dev/null 2>&1 || true; fi
    docker rm -f "$backend" >/dev/null 2>&1 || true
    docker network rm "$network" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
coverage_dir=""
if [[ -n "${TPROXY_COVERAGE_DIR:-}" ]]; then
    mkdir -p -- "$TPROXY_COVERAGE_DIR"
    coverage_dir="$(cd -- "$TPROXY_COVERAGE_DIR" && pwd -P)"
fi
docker network create "$network" >/dev/null
docker run -d --rm --network "$network" --name "$backend" "$image" /tests/lifecycle_backend.py >/dev/null
backend_ip=$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$backend")
docker exec "$backend" python3 -c '
import time, urllib.request
for attempt in range(100):
    try:
        assert urllib.request.urlopen("http://127.0.0.1:18080/", timeout=1).read() == b"network-ok\n"
        break
    except OSError:
        time.sleep(0.05)
else:
    raise RuntimeError("HTTP fixture did not become ready")
'
failed=0
for case in $cases; do
    current="${network}-${case}"
    result=0
    cov_args=()
    if [[ -n "$coverage_dir" ]]; then
        cov_args=(
            -v "$coverage_dir:/coverage"
            -e "LLVM_PROFILE_FILE=/coverage/${firewall}-${case}-%p-%m.profraw"
        )
    fi
    docker run --rm --privileged --network "$network" --name "$current" \
        ${cov_args[@]+"${cov_args[@]}"} \
        -e "TPROXY_TEST_BACKEND=$firewall" \
        -e CHAOS_TPROXY_TEST_ISOLATED=1 -e "TPROXY_TEST_URL=http://${backend_ip}:18080/" \
        "$image" /tests/test_lifecycle.py "LifecycleTests.$case" > "$results/$case.log" 2>&1 || result=$?
    current=""
    printf '%s\t%s\n' "$case" "$result" >> "$results/results.tsv"
    if [ "$result" -eq 0 ]; then
        printf '%s PASS\n' "$case"
    else
        printf '%s FAIL\n' "$case"
        tail -n 20 "$results/$case.log"
        failed=1
    fi
done
printf 'Results saved in %s\n' "$results"
exit "$failed"
