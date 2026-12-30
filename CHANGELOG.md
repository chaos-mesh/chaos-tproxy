# Changelog

Notable changes to chaos-tproxy are recorded here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
This project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0] - 2026-12-30

### Changed

- Prefer native nftables for HTTP interception. Bridge and IPv4 rules fall back independently to ebtables and iptables when needed. [#91](https://github.com/chaos-mesh/chaos-tproxy/pull/91)
- Specify delays in hours or smaller units. Use `24h` instead of `1d`. [#88](https://github.com/chaos-mesh/chaos-tproxy/pull/88)

### Fixed

- Preserve the interface's IPv4 broadcast address during interception and restore its ARP filtering setting on stop. [#90](https://github.com/chaos-mesh/chaos-tproxy/pull/90), [#91](https://github.com/chaos-mesh/chaos-tproxy/pull/91)
- Support more than 15 proxy ports when using iptables. [#94](https://github.com/chaos-mesh/chaos-tproxy/pull/94)
- Prevent incomplete configuration requests on standard input from blocking shutdown. [#94](https://github.com/chaos-mesh/chaos-tproxy/pull/94)
- Keep accepting connections if address lookup fails for a client. [#94](https://github.com/chaos-mesh/chaos-tproxy/pull/94)
- Reject empty TLS certificate and CA files during configuration validation. [#94](https://github.com/chaos-mesh/chaos-tproxy/pull/94)

## [0.6.0] - 2026-11-15

### Changed

- Build release binaries on Debian Bookworm. Prebuilt Linux binaries now require glibc 2.34 or newer. [Build change](https://github.com/chaos-mesh/chaos-tproxy/commit/779477a0d1addc00f20e6a0f75b026e1bc846c5a)

### Fixed

- Restore external HTTP connectivity after stopping HTTPChaos by announcing the original interface's MAC address. [#83](https://github.com/chaos-mesh/chaos-tproxy/pull/83)
- Reject startup before changing the target network if the gateway MAC address cannot be resolved. [#74](https://github.com/chaos-mesh/chaos-tproxy/pull/74)
- Keep log entries associated with the correct HTTP request during asynchronous processing. [#60](https://github.com/chaos-mesh/chaos-tproxy/pull/60)

## [0.5.7] - 2026-10-27

### Changed

- Use Rust 1.99.1 for source and Docker builds. [#81](https://github.com/chaos-mesh/chaos-tproxy/pull/81)

### Fixed

- Wait for proxy configuration validation and listener readiness before reporting successful startup. Roll back networking when startup fails. [#77](https://github.com/chaos-mesh/chaos-tproxy/pull/77)
- Preserve unrelated NAT rules and restore displaced routes on stop. Keep routes added or changed during interception, and restore original routes alongside unchanged backup routes. [#77](https://github.com/chaos-mesh/chaos-tproxy/pull/77), [#79](https://github.com/chaos-mesh/chaos-tproxy/pull/79)
- Preserve repeated headers in HTTP patches and unrelated repeated query parameters in query replacements. [#79](https://github.com/chaos-mesh/chaos-tproxy/pull/79)
- Stop interception when interactive standard input reaches EOF. Preserve queued configuration requests across `Connection: close` and process buffered requests before shutdown. [#79](https://github.com/chaos-mesh/chaos-tproxy/pull/79), [#80](https://github.com/chaos-mesh/chaos-tproxy/pull/80)
- Cancel gateway ping tasks on reload, stop, and startup failure. [#80](https://github.com/chaos-mesh/chaos-tproxy/pull/80)
- Reuse the UDP probe sender socket, match the key supplied to the monitor, and close packet captures before reporting completion. [#80](https://github.com/chaos-mesh/chaos-tproxy/pull/80)
- Return a successful exit status for `--help` and `--version`, and fix `make run` to invoke the built binary. [#80](https://github.com/chaos-mesh/chaos-tproxy/pull/80)

## [0.5.6] - 2026-10-13

### Fixed

- Allow HTTPChaos pause and recovery after the controller moves the original interface's IPv4 address. [#76](https://github.com/chaos-mesh/chaos-tproxy/pull/76)
- Preserve Client and Server role filtering on rule reloads when a secondary IPv4 interface is present. [#76](https://github.com/chaos-mesh/chaos-tproxy/pull/76)

[Unreleased]: https://github.com/chaos-mesh/chaos-tproxy/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/chaos-mesh/chaos-tproxy/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/chaos-mesh/chaos-tproxy/compare/v0.5.7...v0.6.0
[0.5.7]: https://github.com/chaos-mesh/chaos-tproxy/compare/v0.5.6...v0.5.7
[0.5.6]: https://github.com/chaos-mesh/chaos-tproxy/compare/v0.5.5...v0.5.6
