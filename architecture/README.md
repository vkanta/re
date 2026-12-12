# re architecture model

`re.aadl` models a confined worker run as it is merged on `main`, in AADL v2.3. spar analyses it, and `check.sh` gates it. zwinger's model is reused unchanged: `zwinger/` holds `zwinger.aadl` and `zwinger_profile.aadl` from zwinger main 23942ea (v0.1.6 plus zwinger#122, which adds `Zwinger_Profile::Loopback_Port`), pinned by sha256 in `check.sh`. The worker's sandbox is a `Zwinger::Node.Confined`, so zwinger's fail-closed claims are part of re's analysis.

```mermaid
flowchart TD
    requester["device: requester"]
    supervisor["process: supervisor"]
    agent["process: agent"]
    worker["system: worker (Zwinger::Node.Confined)"]
    relay["process: relay"]
    secrets["device: secrets"]
    model["device: model"]
    repo["device: repo"]
    requester --> supervisor
    supervisor --> agent
    agent --> supervisor
    supervisor --> requester
    supervisor --> repo
    worker --> relay
    secrets --> relay
    relay --> model
```

The diagram is `spar emit --format mermaid --root Re::Host.Worker --max-depth 1`, reordered, with the worker's classifier added to its label.

| Component | Code | STPA |
|---|---|---|
| `requester` | the caller: a Claude session, or the owner | CTRL-001, CTRL-006 |
| `supervisor` | `src/worker/run.rs`, `src/worker/worktree.rs` | CTRL-002 |
| `agent` | `re exec`, `src/exec.rs`; runs as `worker.session` | CTRL-003 |
| `worker` | zwinger, with the profile from `src/worker/profile.rs` | CTRL-005 |
| `relay` | `src/worker/relay.rs` | |
| `secrets` | the provider's `token_file` | |
| `model` | the hosted model | CTRL-004 |
| `repo` | the repository the worktree belongs to | |

## What `check.sh` holds
- The vendored zwinger model is zwinger main 23942ea. spar's emitter does not read `Loopback_Port` yet (pulseengine/spar#743).
- The model instantiates 15 components with no spar errors.
- All 15 EMV2 flows are analysed: 8 from zwinger and 7 from re. A lower count means a claim dropped out of the analysis.
- No ItemCommission propagates. Nothing a confined session or a worker's worktree does becomes an action on the host that the profile or the parent did not grant.
- The provider token reaches only the relay. The worker's only network peer is the relay.
- Two known gaps are pinned, so closing either one flips the check:
  - The final record's answer is the model's word, and it reaches the requester's report unchecked (REQ-WORKER-003).
  - spar's `zwinger-profile` emitter cannot express the relay's loopback port, so the worker's network section stays hand-written.

Each check has a planted control that turns it red. The controls are listed in the commit that added this directory.

Run it with spar 0.50 or later and jq:

```sh
architecture/check.sh            # or SPAR=/path/to/spar architecture/check.sh
```

## Not modelled yet
- `re mcp-serve`
- the kapsel shell (CTRL-007)
- web access through zwinger's HTTPS proxy
- the warte swarm sidecar

Each one is added when it lands on `main`, so the model never claims an interface that does not exist.

The worker's `agent` is not declared as an extension of `Zwinger::Session`, because spar does not carry EMV2 annexes through `extends` (pulseengine/spar#742).
