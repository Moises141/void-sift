//! Decides which `window.open` requests may become a sign-in popup.
//!
//! Matching looks only at the real host and path, so a provider name placed in
//! a query string or a look-alike domain does not qualify.

pub fn is_sign_in_popup(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    // Drop any "user@" prefix, then the port.
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = tail[..path_end].to_ascii_lowercase();

    match host.as_str() {
        "accounts.google.com" | "accounts.youtube.com" | "login.microsoftonline.com"
        | "login.live.com" | "appleid.apple.com" => true,
        "github.com" if path == "/login" || path.starts_with("/login/") => true,
        // Company and third-party sign-in servers.
        _ => path.split('/').any(|part| part == "oauth" || part == "oauth2"),
    }
}

#[cfg(test)]
mod tests {
    use super::is_sign_in_popup as ok;

    #[test]
    fn real_sign_in_pages_qualify() {
        assert!(ok("https://accounts.google.com/o/oauth2/v2/auth?client_id=1"));
        assert!(ok("https://github.com/login/oauth/authorize"));
        assert!(ok("https://corp.okta.com/oauth2/default/v1/authorize"));
        assert!(ok("https://LOGIN.microsoftonline.com:443/common"));
    }

    #[test]
    fn tricks_do_not_qualify() {
        assert!(!ok("https://ads.example/?x=/oauth"));
        assert!(!ok("https://ads.example/#accounts.google.com"));
        assert!(!ok("https://accounts.google.com.evil.example/"));
        assert!(!ok("https://accounts.google.com@evil.example/"));
        assert!(!ok("https://evil.example/myoauth2page"));
        assert!(!ok("http://accounts.google.com/"));
        assert!(!ok("https://github.com/loginfake"));
    }
}
