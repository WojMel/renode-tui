//! Protocol version constant and server-compatibility check.
//!
//! Mirrors `renode/ws-api/ts/src/version.ts` and the `Version` constant in
//! `renode/src/Renode/WebSockets/WebSocketAPI.cs`.
//!
//! Versioning: the package major.minor tracks the protocol version; the
//! patch is free for crate-internal fixes.

use semver::Version;

/// Wire protocol version spoken by this client.
///
/// Taken from the package version (`Cargo.toml`), whose major.minor tracks
/// `WebSocketAPI.Version` on the server side.
pub const PROTOCOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Version reported to the server in every request.
///
/// Kept as an alias of [`PROTOCOL_VERSION`] so a future split between
/// "client release version" and "protocol version" is a one-line change.
pub const CLIENT_VERSION: &str = PROTOCOL_VERSION;

/// Returns `true` when `server_version` is compatible with this client.
///
/// Rule (same as TS `isServerCompatible`): the major version must match and
/// the server minor version must be greater than or equal to the client minor
/// version. Unparseable versions are incompatible.
pub fn is_server_compatible(server_version: &str) -> bool {
    let (server, client) = match (
        Version::parse(server_version),
        Version::parse(CLIENT_VERSION),
    ) {
        (Ok(server), Ok(client)) => (server, client),
        _ => return false,
    };
    server.major == client.major && server.minor >= client.minor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatible_versions() {
        assert!(is_server_compatible("1.11.0"));
        assert!(is_server_compatible("1.12.3"));
        assert!(is_server_compatible("1.99.0"));
    }

    #[test]
    fn incompatible_versions() {
        assert!(!is_server_compatible("1.10.9"));
        assert!(!is_server_compatible("2.11.0"));
        assert!(!is_server_compatible("0.11.0"));
        assert!(!is_server_compatible("not-a-version"));
        assert!(!is_server_compatible(""));
    }
}
