//! Wire types shared by the T3 Code server and its clients.

/// Protocol version spoken by this build. Placeholder until the wire contract is ported.
pub const PROTOCOL_VERSION: u32 = 0;

#[cfg(test)]
mod tests {
    use super::PROTOCOL_VERSION;

    #[test]
    fn protocol_version_is_unreleased() {
        assert_eq!(PROTOCOL_VERSION, 0);
    }
}
