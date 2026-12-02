# Native Nitka controller

`ncproxy --nitka-socket` enables the experimental `ncproxy.io/http-cargo/v0.1`
resource kind. Its first contract is plaintext HTTP from a numeric TCP bind,
an exact hostname and a path prefix to a same-node Cargo and port. Distinct
hostnames can share a bind. Declare each bind and hostname pair once. The
standard installer continues to use Nginx.
[Two-replica Statefile](../../examples/nitka_http_cargo.yml)

## Run on a development node

Use a clean binary from Nitka commit `8b4bbf1c7dcc05a0e18935f71ffcda630aae8ca9`.
The controller checks the commit and clean-tree metadata reported by the
private API. [Pinned release-verification build](https://github.com/next-hat/nitka/actions/runs/46912660089)

Each Nitka deployment needs one dedicated controller, a private
state directory on a local persistent volume, and an independent writable
runtime directory for the NanoCL callback socket. Nitka owns its SQLite
database and material directory. ncproxy reads NanoCL's inventory and does
not store a second declaration database.

Run the processes under the same numeric UID as NanoCL for this setup. Nitka
checks the connecting peer's UID and uses a `0600` management socket. The
NanoCL callback also uses `0600`. Share the appropriate parent directories
when running the processes in separate containers. Mount the directory that
contains each socket so its path remains usable after the socket is recreated.
Mount Nitka's state directory read-only in ncproxy.
Run Nitka where it can reach local Cargo bridge addresses. Give it a dedicated
traffic bind during development so that it can coexist with Nginx.

For example, use a short absolute path to keep socket names within Unix limits.
In a shell on the development node, create an explicitly empty managed source
and start Nitka in the foreground.

```sh
run=$(mktemp -d /tmp/nc-nitka.XXXXXXXX)
mkdir -m 700 "$run/state" "$run/resources"
printf 'includes = ["%s/resources"]\n' "$run" > "$run/config.k"
printf 'http = {}\n' > "$run/resources/empty.k"
nitka --config "$run/config.k" --state-dir "$run/state"
```

With NanoCL and Nitka running, start `ncproxy` in another shell with the same
`run` value. The callback path must be visible to NanoCL at the same path.

```sh
ncproxy --nitka-socket "$run/state/control.sock" \
  --callback-socket "$run/proxy.sock"
```

`--nanocl-socket` selects a development daemon socket when it differs from
`/run/nanocl/nanocl.sock`. `--callback-socket` defaults to
`/run/nanocl/nitka-proxy.sock`. Keep the registered callback path stable across
controller restarts. Apply the example once the controller has registered the
resource kind, and then probe the listener.

```sh
nanocl state apply -s examples/nitka_http_cargo.yml
curl --resolve demo.test:18080:127.0.0.1 http://demo.test:18080/
curl --unix-socket "$run/state/control.sock" http://localhost/v1/status
```

## Reconciliation contract

NanoCL calls ncproxy to validate the declaration before persisting a create or
update, and to admit a delete before removing its declaration. The native
callback accepts intent. Runtime publication begins after the database commit.
Rejected callbacks and aborted database transactions therefore leave the
desired graph unchanged. A valid declaration can persist while Nitka has a
transient runtime failure. A successful Statefile operation indicates persisted
intent. The controller logs a revision as settled after Nitka confirms the
exact active desired revision.

The controller rebuilds the complete desired graph from committed rules and
the daemon's authoritative Cargo process inventory at startup and every three
seconds after a reconciliation attempt. It reuses ncproxy's readiness,
retained-rollout, candidate, sandbox and local-node endpoint selection. A
successful empty inventory publishes `targets: []`, leaving the listener in
place and returning HTTP 503 for proxy requests. Failed inventory reads defer
the entire publication and preserve the last active configuration. Delete
the rule before removing its Cargo. Stop the Cargo to exercise zero ready
replicas while retaining the declaration.

The controller sends one revision-checked batch of upserts and removals, then
reconciles and checks settlement. If Nitka rejects activation, its desired
revision may be ahead of the last active revision. A retry rereads Nitka's
canonical revisions and apply status. Changes committed during a scan are
picked up by a later scan. Resources use deterministic names derived from the
bind or full NanoCL resource name. Reserve names of the form `ncproxy-`
followed by 48 lowercase hex digits under Nitka's `api/manual` writer for this
controller. A transaction supports up to 256 operations, including removals.
Reconciliation stays pending if the graph is invalid or exceeds that bound.

For Phase 1, use independent process supervision with one controller per Nitka
state. Persist the Nitka volume across process and container restarts. Later
container replacement can use Nitka's verified handover support and a dedicated
orchestrator, while leaving its API and data volume stable.

## Specification direction

Keep the protocol, listener, match and target explicit. Add separate inbound
TLS server identity and client trust, and outbound TLS server verification and
optional client identity, with NanoCL secret references. Represent timeouts,
headers, admission, retries and cache behavior as typed policies with Nitka's
semantics. Add target variants only when needed by a migrated workload. Keep
proxy tuning on the data plane. Review policy and URI differences using
[Nitka's NanoCL compatibility notes](https://github.com/next-hat/nitka/blob/8b4bbf1c7dcc05a0e18935f71ffcda630aae8ca9/docs/NGINX_CONFIGURATION.md#nanocl-http-rule-translation).

## Phase 2 priorities

1. Add hosted coverage for real Cargo rollouts, control-plane interruptions,
   revision conflicts and lost acknowledgements. Surface pending and active
   revisions to operators. Use Cargo events to expedite changes while keeping
   complete reconciliation for recovery.
2. Extend HTTP translation to inbound TLS, verified upstream TLS and credential
   rotation, then add the typed route policies used by migration workloads.
3. Add native TCP, TLS passthrough and UDP rules, with cold replacement for
   UDP process upgrades. Add the controlled container handover separately.
4. Validate packaging, migration and rollback on hosted infrastructure before
   changing installer defaults. Track HTTP/3 with upstream Pingora support.
