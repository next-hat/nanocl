# Ubuntu 26.04 runner migration

Atlas runs Clippy and Fmt on Ubuntu 26.04. Tests and E2E use Ubuntu 24.04
for their normal runs and Ubuntu 26.04 for the compatibility probe.
The required `ubuntu_test` check keeps its existing name.

The Linux x64 workers carry `atlas-nanocl`, `atlas-nanocl-public-ci` and
their Ubuntu version label. Workers available to this public repository
must isolate each job, including fork contributions, from other jobs and
from Atlas credentials. Tests and E2E additionally select `nanocl-system-vm`.
Each job needs its own disposable VM because it installs and restarts the
system Docker daemon and bind-mounts the checkout into containers.

## Probe

`Ubuntu 26.04 compatibility` calls the actual Tests and E2E workflows with
`runner: ubuntu-26.04`. It runs on pull requests changing the probe or either
workflow, and can be rerun from Actions → Ubuntu 26.04 compatibility → Run
workflow. After this workflow reaches `nightly`, it can also be dispatched for
a migration branch:

```sh
gh workflow run ubuntu-26.04.yml --repo next-hat/nanocl --ref <branch>
```

Both jobs must pass; failures are not hidden with `continue-on-error`. Keep this
optional probe out of required branch checks until migration is complete.
The probe inherits no repository secrets and skips Codecov upload. Buildx and
Rust caches are separated by runner image. It uses the same Docker images,
Compose setup, `/run/nanocl` sockets, coverage tests and Bats suite as normal CI.
The downloaded Ubuntu **24.04 guest** image intentionally remains unchanged:
the experiment changes the runner host, not the VM fixture.

## Deliberate migration follow-up

- Record both probe run URLs, commit SHA and runner image versions in the PR.
- Compare failures with the 24.04 Tests and E2E jobs on the same commit. Fix only
  demonstrated host-specific failures; retain the pin if either path fails or
  cannot be run. An unrelated failure is not proof of incompatibility or success.
- Before lifting the Tests and E2E pin, confirm that the 26.04 probe, Clippy
  and Fmt pass, then update the normal Tests and E2E selectors in a migration PR.
- Rerun normal Tests and E2E after that change. Remove the temporary probe once
  the new host is established. Keep the 24.04 guest fixture unless its own
  migration is being tested separately.
