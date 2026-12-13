//! The non-Windows side of the service module.
//!
//! Every entry point fails with the same message. A specific one is better
//! than a generic "command not found": the user asked for a Windows facility
//! and is on Linux, and saying so plainly saves them from looking for a bug.

use anyhow::anyhow;

/// The error every unsupported-platform entry point returns.
pub fn unsupported() -> anyhow::Error {
    anyhow!(
        "service management is currently supported on Windows only.\n\
         hint: use systemd or launchd instead — see the deployment docs."
    )
}

#[cfg(test)]
mod tests {
    use super::unsupported;

    #[test]
    fn the_unsupported_error_says_which_platform_is_supported() {
        let message = unsupported().to_string();
        assert!(message.contains("Windows only"), "{message}");
        assert!(message.contains("systemd"), "{message}");
    }
}
