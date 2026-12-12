#!/usr/bin/env bash
# Gate for re's AADL model (architecture/re.aadl). Runs spar on Re::Host.Worker and fails unless:
#   1. the vendored zwinger model is the one from the pinned zwinger commit (sha256 below);
#   2. spar reports no errors, and the instance has the expected 15 components;
#   3. every EMV2 flow is analysed: 8 from zwinger's node and 7 from re. A lower count means a
#      claim dropped out of the analysis (as `extends` does today, pulseengine/spar#742);
#   4. fail-closed: no ItemCommission propagates, neither zwinger's (the confined session's
#      host access) nor re's (the parent's git on the repository);
#   5. the provider token reaches only the relay, and the worker's only network peer is the relay;
#   6. known gap, pinned: a wrong answer from the model reaches the requester's report
#      (supervisor's model_word path and its out propagation on report_out). spar ignores
#      sinks, so closing it means removing that out propagation; that flips this check;
#   7. known gap, pinned: spar's zwinger-profile emitter cannot express the relay's loopback
#      port. Zwinger_Profile has Loopback_Port since zwinger#122, but the emitter does not read
#      it yet (pulseengine/spar#743), so the worker's network section stays hand-written in
#      src/worker/profile.rs. Once it can, this fails, and the emitted fragment replaces the
#      hand-written one.
#
# Usage: architecture/check.sh   (needs spar 0.50 or later and jq; SPAR overrides the binary)
set -euo pipefail

dir="$(cd "$(dirname "$0")" && pwd)"
spar="${SPAR:-spar}"
files=("$dir/zwinger/zwinger.aadl" "$dir/zwinger/zwinger_profile.aadl" "$dir/re.aadl")
fail=0

# zwinger main 23942eabb2bd5c0a57506aa97be77645c5af131c (v0.1.6 plus zwinger#122), architecture/*.aadl.
pins="75e9ab7ef0cd31a8be2cfe793b2bb3f96093955cb2d3f1f5e5bcdd95a7fbaf4b  zwinger.aadl
d0015ecfde6d148b0126552d8ee612988926eb24114f6f92edec08a758f5fb04  zwinger_profile.aadl"
if (cd "$dir/zwinger" && shasum -a 256 -c - >/dev/null <<<"$pins"); then
  echo "ok   vendor: zwinger model matches zwinger 23942ea"
else
  echo "FAIL vendor: architecture/zwinger/ differs from zwinger 23942ea"; fail=1
fi

json="$("$spar" analyze --root Re::Host.Worker --format json "${files[@]}" 2>/dev/null)" || {
  echo "spar analyze exited non-zero" >&2
  exit 1
}

n="$(jq '.diagnostics | length' <<<"$json")"
errs="$(jq '[.diagnostics[] | select(.severity == "error")] | length' <<<"$json")"
if [ "$n" -eq 0 ]; then echo "FAIL model: spar returned no diagnostics at all"; fail=1; fi
if [ "$errs" -ne 0 ]; then
  echo "FAIL model: $errs spar error(s)"
  jq -r '.diagnostics[] | select(.severity == "error") | "  " + .message' <<<"$json"
  fail=1
else
  echo "ok   model: 0 errors in $n diagnostics"
fi

comps="$(jq '[.instance | .. | objects | select(has("category"))] | length' <<<"$json")"
if [ "$comps" -ne 15 ]; then echo "FAIL model: $comps components, expected 15"; fail=1; else echo "ok   model: 15 components"; fi

flows="$(jq -r '[.diagnostics[] | select(.analysis == "emv2_propagation") | .message
  | capture("(?<n>[0-9]+) local flow") | .n] | first // "0"' <<<"$json")"
if [ "$flows" -ne 15 ]; then
  echo "FAIL emv2: $flows local flows analysed, expected 15 (8 zwinger + 7 re)"; fail=1
else
  echo "ok   emv2: 15 local flows analysed (8 zwinger + 7 re)"
fi

commission="$(jq '[.diagnostics[] | select(.message | test("error type .ItemCommission."))] | length' <<<"$json")"
if [ "$commission" -ne 0 ]; then
  echo "FAIL fail-closed: an ItemCommission propagates"
  jq -r '.diagnostics[] | select(.message | test("error type .ItemCommission.")) | "  " + .message' <<<"$json"
  fail=1
else
  echo "ok   fail-closed: no ItemCommission propagates"
fi

conns="$(jq -c '[.instance.connections[] | {s: .source, d: .destination}]' <<<"$json")"
token="$(jq -r '[.[] | select(.s | startswith("secrets.")) | .d] | join(",")' <<<"$conns")"
egress="$(jq -r '[.[] | select(.s | test("^worker\\.(session\\.)?egress$")) | .d] | join(",")' <<<"$conns")"
if [ "$token" = "relay.token_in" ]; then echo "ok   token: reaches only the relay"; else echo "FAIL token: reaches ${token:-nothing}"; fail=1; fi
if [ "$egress" = "relay.chat_in" ]; then echo "ok   network: the worker's only peer is the relay"; else echo "FAIL network: worker egress reaches ${egress:-nothing}"; fail=1; fi

gap="$(jq '[.diagnostics[] | select(.message | test("^error propagation chain: [1-9][0-9]* components downstream of .supervisor. for error type .ValueError."))] | length' <<<"$json")"
if [ "$gap" -eq 0 ]; then
  echo "FAIL gap: a wrong answer no longer reaches the report; if that is closed, update re.aadl's header and this check"; fail=1
else
  echo "ok   gap pinned: a wrong answer reaches the requester's report (REQ-WORKER-003)"
fi

if emitted="$("$spar" emit --format zwinger-profile --root Re::Host.Worker --session worker.session "${files[@]}" 2>&1)"; then
  echo "FAIL emit: spar now emits the worker's network section; replace the hand-written one in src/worker/profile.rs with it"
  printf '%s\n' "$emitted" | sed 's/^/  /'
  fail=1
elif grep -q 'neither it nor an ancestor has Zwinger_Profile::Host' <<<"$emitted"; then
  echo "ok   gap pinned: the emitter cannot express the relay's loopback port yet"
else
  echo "FAIL emit: unexpected emitter error"; printf '%s\n' "$emitted" | sed 's/^/  /'; fail=1
fi

exit "$fail"
