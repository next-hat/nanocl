# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-01

### Breaking

- Run `ncvpnkit` with `nanocld` 0.20. The 0.20 client requires timestamps with
  a UTC offset when reading events and proxy rules.

### Changed

- Forward the daemon socket independently of the optional proxy. Activate
  proxy ports when the `system.ncproxy` Cargo runs and release them when it stops.
- Restore missing forwards on reconnection and retry failed port changes
  without waiting for a proxy restart.

## [0.9.0] - 2026-12-31

### Changed

- Use the NanoCL 0.19 client.
- Migrate the networking stack to ntex 4.13 and require Rust 1.101.0 for builds.
- Refresh Rust dependencies to their latest compatible stable releases.

## [0.8.0] - 2026-09-05

### Core

- Upgrade dependencies

### Changed

- Use the Nanocl 0.18 client and controller API dependencies.

## [0.7.0] - 2025-09-12

### Core

- Upgrade dependencies
- Nanocl 0.17.0 compatibility

## [0.6.3] - 2025-03-14

### Changed

- Dependencies update

## [0.6.2] - 2024-11-24

### Changed

- Use of ntex-util 2.6.1 to remove debug print

## [0.6.1] - 2024-11-23

### Changed

- Use of nanocld_client 0.16.1 with better ssl/tls handling
- Dependencies update

## [0.6.0] - 2024-11-01

### Changed

- Use of nanocld_client 0.16.0

## [0.5.0] - 2024-06-11

### Changed

- Use of nanocld_client 0.15.0

## [0.4.0] - 2024-05-08

### Changed

- Use of nanocld_client 0.14.0

## [0.3.0] - 2023-12-28

### Changed

- Use of nanocld_client 0.13.0

## [0.2.0] - 2023-12-22

### Changed

- Use of nanocld_client 0.12.0

## [0.1.1] - 2023-11-06

### Changed

- Upgrade dependencies

## [0.1.0] - 2023-04-07

### Added

- Watch nanocld event for new Resource ProxyRule to add or remove vpnkit rule.
