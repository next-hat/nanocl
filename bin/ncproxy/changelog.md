# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.17.0] - 2027-01-01

### Breaking

- Run `ncproxy` with `nanocld` 0.20. The 0.20 client requires timestamps with
  a UTC offset when reading events, resources and workload status.

### Changed

- Ship the proxy controller as a NanoCL Statefile. Give the daemon group
  access to the proxy socket on each start.

## [0.16.0] - 2026-12-31

### Breaking

- Access logging is now off by default. Remove `Target.DisableLogging` from
  Cargo and VM targets and set `Target.EnableLogging` to `true` to opt in.
  ncproxy no longer parses JSON access logs or sends HTTP and stream access
  metrics to nanocld.
- Existing installations require a one-time migration to Nginx startup locks.
  Stop all controllers, Nginx instances and launchers sharing the same state
  or PID file before following the [upgrade procedure](readme.md#startup-fencing-and-upgrading).

### Changed

- Use the NanoCL 0.19 client.
- Migrate the networking stack to ntex 4.13 and require Rust 1.101.0 for builds.
- Refresh Rust dependencies to their latest compatible stable releases.
- Write optional HTTP and TCP/UDP access logs separately to `log/access.log`
  and `log/stream.log`. HTTP access logs omit request bodies, query strings
  and Referer URLs. Error logs can still include full URLs and Referer headers.

### Fixed

- Return HTTP 502 when the request host differs from the configured domain.
- Keep HTTPS upstreams on TLS during rule refresh. If a required credential
  is missing or invalid, affected locations can return HTTP 503 while other
  locations continue serving traffic.
- Retry route and listener updates after Docker restarts and temporary
  lookup failures without waiting for another event.
- Remove stale health sockets only after checking that they are disconnected.
  Block startup when an interrupted write or rollback leaves the Nginx
  configuration in an uncertain state.
- Refresh routes and listeners after a missed inventory notification or
  Secret rotation even if the event stream stays open. Recheck concurrent
  rule updates before they can restore older credentials.
- Render UDP proxy rules correctly, reject unsupported UDP with TLS, and
  attempt to restore changed credentials if a proxy configuration is rejected,
  reporting rollback failures.
- Keep Nginx configuration checks from leaving an empty runtime PID file.
- Explicitly enable TLS on the default HTTPS listeners while preserving
  handshake rejection and `reuseport`.
- Verify a serving Nginx worker through a private local HTTP probe and require
  the requested configuration generation to answer before a reload succeeds.
  Bound readiness waits and preserve reload serialization when new events arrive.

## [0.15.1] - 2026-09-16

### Added

- Typed per-location reverse-proxy options for request and response buffering,
  body size and timeouts, cache zones, upstream retry behavior, and error
  interception. These options are rendered inside the generated Nginx
  `location` block and remain optional for backward compatibility.


## [0.15.0] - 2026-03-25

### Added

- Default server with reuseport to avoid binding problem
- More header in logs to support cloudflare real ip
- Integrated Nginx data plane and health endpoint; proxy rules no longer require updates through a separate `nproxy` container.
- Named Docker network selectors backed by nanocld's persisted network
  inspection data.

### Changed

- Drop old ssl version support
- Improve the default global Nginx configuration and HTTP 502 page.
- Proxy targets use canonical `{namespace}.{name}` Cargo and VM keys and resolve
  the network owner for both direct single-container Cargoes and shared-sandbox
  multi-container Cargoes.
- Cargo routes are handed over only after the committed replacement is ready
  and healthy; a healthy retained route remains active during replacement.

### Fixed

- Rebuild all committed proxy rules on startup and event-stream reconnect,
  removing stale configuration left by changes made while ncproxy was offline.
- Validate Nginx configuration before each transactional reload and restore the
  previous configuration if validation or reload fails.
- Remove routes for stopped, unhealthy, or addressless Cargo processes.

## [0.14.0] - 2025-09-12

### Added

- Hsts configuration from the proxy rule by [n0tank3sh](https://github.com/n0tank3sh)
- Http3 experimental support

## [0.13.3] - 2025-03-14

### Changed

- Upgrade dependencies

## [0.13.2] - 2024-11-24

### Changed

- Use of ntex-util 2.6.1 to remove

## [0.13.1] - 2024-11-23

### Changed

- Use of nanocld_client 0.16.1 with better ssl/tls handling
- Dependencies update

### Fixed

- shared ssl_session_cache

## [0.13.0] - 2024-11-01

### Changed

- Use of nanocld_client 0.16.0
- Correctly choose the network for a target
- Use `NetworkKind` to select the network to bind

### Fixed

- TLS proxy for end to end encryption

## [0.12.0] - 2024-06-11

### Core

- Update ntex to version 2

### Added

- Limit request zone for http

### Changed

- Removed redrection to https in favor of hsts

## [0.11.0] - 2024-05-08

### Changed

- Use the new event system from the daemon

### Added

- AllowedIps to allow specific ip address to reach exposed services

### Fixed

- Tcp with ssl
- Set a specific path for a target when using http

## [0.10.1] - 2023-12-30

### Fixed

- SSL redirection even when not enabled

## [0.10.0] - 2023-12-28

### Changed

- state-dir option to match with nproxy.
- Use of nanocld_client 0.13.0.
- Use of template system for config file generation.

### Added

- Metrics saving for http and stream.
- Reload task that can be canceled to avoid burst from large Statefile.
- Test file generation on creation and heal config if test fail.

### Fixed

- Openssl linking.

## [0.9.0] - 2023-12-22

### Changed

- Update to nanocld_client 0.12
- Added more logs

## [0.8.0] - 2023-11-06

### Changed

- Use of symbolic link to enable or not a config with `available` and `enabled` directories

## [0.7.0] - 2023-10-04

### Added

- Option All to bind all network interfaces [@anonkey](https://github.com/anonkey)

### Changed

- Public no longer bind all network interfaces [@anonkey](https://github.com/anonkey)
- Removed reopen on reload [@anonkey](https://github.com/anonkey)
- Better error handling on reload [@anonkey](https://github.com/anonkey)

## [0.6.0] - 2023-07-04

### Added

- Allow Stream and Http inside the same array

## [0.5.0] - 2023-06-03

### Changed

- Target use generic Target `Key`, `Port` and `Watch` require to specify if it's cargo or vm with `.c` or `.v`.
- The `ProxyRule` is now created at runtime.

### Added

- Options `DisableLogging` and `Path` for `CargoTarget` to disable logging for specific path.

### Fixed

- Thread background crash if `/var/log/nginx/access` doesn't exists.
- Updating a cargo wasn't refreshing the nginx config when using `nanocl cargo revert`.

## [0.4.3] - 2023-05-14

### Added

- SSL certificate as authentication

## [0.4.2] - 2023-05-14

### Fixed

- Config generation that make nginx crash when cargo instances have invalid ip address

## [0.4.1] - 2023-05-10

### Added

- `Headers` and `Version` options

## [0.4.0] - 2023-05-05

### Fixed

- network namespace binding

### Added

- http and tcp/udp json output norm for metrics
- Untagged rules and target for cleaner rule definition

### Fixed

- Image name

## [0.3.1] - 2023-04-14

### Fixed

- Reload command with correct cargo name

## [0.3.0] - 2023-04-15

### Added

- Event Watching from nanocl daemon
- Proxy Rule accept namespace as network
