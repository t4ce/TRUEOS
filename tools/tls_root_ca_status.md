# TLS Root CA & Certificate Verification Status

## Summary / Decision

No code changes were made. TRUEOS already ships an embedded Mozilla root CA bundle and enforces strict end-to-end TLS certificate-chain verification across secure DNS and all other kernel TLS clients. Adding a warn-and-proceed bypass was intentionally rejected because it would weaken working fail-closed verification.

## Current State

- **Crypto & trust-anchor crates** (`Cargo.toml`, `Cargo.lock`):
  - `webpki-roots` (`1.0.11`) byte-embeds Mozilla's root CA store directly into the kernel binary.
  - `rustls` (`0.23.46`) + `rustls-rustcrypto` (`0.0.2-alpha`) handle TLS handshakes and signature verification (`no_std` + `alloc`).
- **TLS client wiring** (`src/net/tls.rs`):
  - `TlsRoots::mozilla()` populates `rustls::RootCertStore` from `webpki_roots::TLS_SERVER_ROOTS`.
  - `TlsClient::new` builds `rustls::client::ClientConfig::builder_with_details(provider, time_provider)` with `.with_root_certificates(roots.store.clone())`, performing strict chain, SNI/hostname, signature, and validity-window checks.
- **Wall-clock time source** (`src/net/tls_socket.rs`, `src/r/time.rs`):
  - `KernelTime` supplies Unix seconds from NTP (`crate::r::net::ntp::current_unix_seconds`) with fallback to `crate::time::unix_time_seconds` (`boot_timestamp` or `KERNEL_BUILD_UNIX_SECONDS + uptime`).
- **Secure DNS & other consumers** (`src/r/net/dns.rs`):
  - Both DoH (`:443`) and DoT (`:853`) connect through `tls_socket` using `TlsRoots::mozilla()`, as do HTTPS, WSS, SMTP, POP3, and IRC.

## Optional Future Polish (Non-Urgent, Keeps Strict Verification)

1. **Cache `TlsRoots::mozilla()`**: Store the `Arc<rustls::RootCertStore>` in a `spin::Once` in `src/net/tls.rs` so frequent TLS opens (especially DoH/DoT lookups) clone the `Arc` rather than rebuilding the root store each time.
2. **Richer strict failure diagnostics**: Include `server_name` in `src/net/tls.rs` (`pump`) handshake/record failure logs and optionally log `rustls::Error::InvalidCertificate(_)` at `LogLevel::Important` (via `log_important!` on target `"tls"` / `"net"`) while keeping handshakes fail-closed.
3. **Routine CA hygiene**: Periodically bump `webpki-roots` during dependency maintenance so root CA rotations stay current.
