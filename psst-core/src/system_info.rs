/// Operating System as given by the Rust standard library
pub const OS: &str = std::env::consts::OS;

/// Stable installation identity shared by AP login, tokens and license requests.
pub fn device_id() -> &'static str {
    static ID: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let host = sysinfo::System::host_name().unwrap_or_default();
        let profile = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        derive_device_id(&host, &profile)
    });
    ID.as_str()
}

fn derive_device_id(host: &str, profile: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut hash = Sha1::new();
    hash.update(b"psst-device-v1\0");
    hash.update(host.as_bytes());
    hash.update([0]);
    hash.update(profile.as_bytes());
    format!("{:x}", hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::derive_device_id;

    #[test]
    fn device_identity_separates_hosts_profiles_and_field_boundaries() {
        let original = derive_device_id("host", "profile");
        assert_eq!(original, derive_device_id("host", "profile"));
        assert_ne!(original, derive_device_id("other", "profile"));
        assert_ne!(original, derive_device_id("host", "other"));
        assert_ne!(derive_device_id("ab", "c"), derive_device_id("a", "bc"));
    }
}

/// Client ID for desktop keymaster client
pub const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";

/// The semantic version of the Spotify desktop client
pub const SPOTIFY_SEMANTIC_VERSION: &str = "1.2.52.442";

/// Wire protocol version corresponding to the semantic version above.
pub const SPOTIFY_PROTOCOL_VERSION: u64 = 124_200_290;
