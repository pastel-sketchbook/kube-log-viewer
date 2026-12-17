//! Pure authentication error classification policy.
//!
//! Contains zero I/O or async runtime dependencies so [`crate::session`] can
//! detect expired credentials without importing subprocess runners.

/// Check whether a Kubernetes or Azure error message indicates expired or
/// missing credentials.
pub fn is_auth_error(raw: &str) -> bool {
    let lower = raw.to_lowercase();

    // Azure AD / Entra ID token errors
    lower.contains("aadsts")
        || lower.contains("az login")
        || lower.contains("kubelogin")
        || lower.contains("interactive_browser")
        || (lower.contains("token") && lower.contains("expir"))
        // HTTP 401 from API server
        || lower.contains("unauthorized")
        || (lower.contains("401") && (lower.contains("auth") || lower.contains("credential")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_azure_and_unauthorized_errors() {
        assert!(is_auth_error("AADSTS700082: refresh token expired"));
        assert!(is_auth_error("Please run `az login` to setup account"));
        assert!(is_auth_error("kubelogin failed to acquire token"));
        assert!(is_auth_error("HTTP 401 Unauthorized"));
        assert!(is_auth_error("401 invalid credential"));
        assert!(is_auth_error("token has expired"));
    }

    #[test]
    fn ignores_non_auth_errors() {
        assert!(!is_auth_error("connection refused"));
        assert!(!is_auth_error("pod not found (404)"));
        assert!(!is_auth_error("context deadline exceeded"));
    }
}
