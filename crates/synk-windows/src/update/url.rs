//! GitHub Release URL pinning, redirect validation, numeric `SemVer` comparison, and release JSON parsing.

use std::fmt;

use serde::Deserialize;

/// GitHub API endpoint queried at most once per 24 hours when the main window opens.
pub(crate) const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/EphremTil17/synk/releases/latest";

/// Maximum accepted release metadata JSON size (1 MiB).
pub(crate) const MAX_RELEASE_JSON_BYTES: u64 = 1024 * 1024;

/// Maximum accepted signature file size (4 KiB; a base64 Ed25519 signature is ~88 bytes).
pub(crate) const MAX_SIGNATURE_BYTES: u64 = 4096;

/// Maximum accepted installer download size (100 MiB).
pub(crate) const MAX_INSTALLER_BYTES: u64 = 100 * 1024 * 1024;

/// Maximum release notes text retained for the UI banner (16 KiB).
const MAX_NOTES_BYTES: usize = 16 * 1024;

/// Exact HTTPS host allowlist for update checks, redirects, and release asset downloads.
const ALLOWED_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Validated HTTPS URL pinned to one of [`ALLOWED_HOSTS`] on port 443.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinnedHttpsUrl {
    pub host: String,
    pub path_and_query: String,
}

impl PinnedHttpsUrl {
    /// Parse `raw` as an HTTPS URL on port 443 whose host matches [`ALLOWED_HOSTS`] exactly.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| "update URL has no scheme".to_owned())?;
        if !scheme.eq_ignore_ascii_case("https") {
            return Err(format!("refused non-HTTPS update URL scheme {scheme:?}"));
        }
        if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("update URL contains whitespace or control characters".to_owned());
        }
        // Strip fragment if present before splitting authority and path.
        let before_fragment = rest.split('#').next().unwrap_or(rest);
        let split_at = before_fragment
            .find(['/', '?'])
            .unwrap_or(before_fragment.len());
        let authority = &before_fragment[..split_at];
        let suffix = &before_fragment[split_at..];

        if authority.is_empty()
            || authority.contains('@')
            || authority.contains('\\')
            || authority.contains('[')
            || authority.contains(']')
        {
            return Err("update URL authority is invalid".to_owned());
        }
        let host = match authority.split_once(':') {
            Some((h, port)) => {
                if port != "443" {
                    return Err(format!("refused non-443 update port {port:?}"));
                }
                h
            }
            None => authority,
        };
        let host_lower = host.to_ascii_lowercase();
        if !ALLOWED_HOSTS.contains(&host_lower.as_str()) {
            return Err(format!("refused untrusted update host {host:?}"));
        }

        let path_and_query = if suffix.is_empty() {
            "/".to_owned()
        } else if suffix.starts_with('?') {
            format!("/{suffix}")
        } else if suffix.starts_with('/') {
            if suffix.contains('\\') {
                return Err("update URL path contains backslash".to_owned());
            }
            suffix.to_owned()
        } else {
            return Err("update URL path is invalid".to_owned());
        };

        Ok(Self {
            host: host_lower,
            path_and_query,
        })
    }

    /// Resolve a `Location` redirect target against `self`, validating HTTPS and the host allowlist.
    pub(crate) fn resolve_redirect(&self, location: &str) -> Result<Self, String> {
        let loc = location.trim();
        if loc.is_empty() {
            return Err("redirect had an empty Location header".to_owned());
        }
        if loc.contains("://") {
            return Self::parse(loc);
        }
        if let Some(without_slashes) = loc.strip_prefix("//") {
            return Self::parse(&format!("https://{without_slashes}"));
        }
        if loc.starts_with('/') {
            return Self::parse(&format!("https://{}{loc}", self.host));
        }
        Err(format!("unsupported relative redirect target {loc:?}"))
    }
}

impl fmt::Display for PinnedHttpsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "https://{}{}", self.host, self.path_and_query)
    }
}

/// Strict three-part numeric semantic version (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parse `"v0.5.1"` or `"0.5.1"` strictly as three ASCII integer components with no surrounding
    /// whitespace, leading zeros, or prerelease suffixes.
    pub(crate) fn parse_tag(raw: &str) -> Result<Self, String> {
        let bare = raw.strip_prefix('v').unwrap_or(raw);
        let mut parts = bare.split('.');
        let parse_part = |part: Option<&str>| -> Result<u64, String> {
            let p = part.ok_or_else(|| format!("invalid version {raw:?}"))?;
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid version {raw:?}"));
            }
            if p.len() > 1 && p.starts_with('0') {
                return Err(format!("leading zero in version {raw:?}"));
            }
            p.parse::<u64>()
                .map_err(|_| format!("overflow in version {raw:?}"))
        };
        let major = parse_part(parts.next())?;
        let minor = parse_part(parts.next())?;
        let patch = parse_part(parts.next())?;
        if parts.next().is_some() {
            return Err(format!("extra components in version {raw:?}"));
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    /// Compile-time strict parser for `major.minor.patch` (used for `synk_core::APP_VERSION`).
    pub(crate) const fn parse_const(raw: &str) -> Self {
        let bytes = raw.as_bytes();
        let mut idx = 0usize;
        let mut parts = [0u64; 3];
        let mut part = 0usize;
        while part < 3 {
            let start = idx;
            let mut value = 0u64;
            while idx < bytes.len() && bytes[idx] != b'.' {
                let b = bytes[idx];
                assert!(b.is_ascii_digit(), "APP_VERSION must be numeric SemVer");
                assert!(
                    !(idx == start && b == b'0' && idx + 1 < bytes.len() && bytes[idx + 1] != b'.'),
                    "APP_VERSION must not contain leading zeros"
                );
                value = value * 10 + (b - b'0') as u64;
                idx += 1;
            }
            assert!(idx > start, "APP_VERSION has an empty SemVer component");
            parts[part] = value;
            part += 1;
            if part < 3 {
                assert!(
                    idx < bytes.len() && bytes[idx] == b'.',
                    "APP_VERSION must have three dot-separated components"
                );
                idx += 1;
            }
        }
        assert!(idx == bytes.len(), "APP_VERSION has trailing characters");
        Self {
            major: parts[0],
            minor: parts[1],
            patch: parts[2],
        }
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseJson {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAssetJson>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAssetJson {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// Validated release candidate ready to display or download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedRelease {
    pub version: SemVer,
    pub notes: String,
    pub installer_url: PinnedHttpsUrl,
    pub installer_size: u64,
    pub signature_url: PinnedHttpsUrl,
    pub signature_size: u64,
}

/// Parse a GitHub `/releases/latest` payload, refusing drafts, prereleases, non-upgrades,
/// missing `.exe`/`.sig` assets, untrusted asset URLs, or oversized assets.
pub(crate) fn parse_release_response(
    json_text: &str,
    current_version: SemVer,
    dismissed_version: Option<SemVer>,
) -> Result<Option<VerifiedRelease>, String> {
    if json_text.len() as u64 > MAX_RELEASE_JSON_BYTES {
        return Err("release response exceeded size limit".to_owned());
    }
    let parsed: ReleaseJson =
        serde_json::from_str(json_text).map_err(|err| format!("malformed release JSON: {err}"))?;
    if parsed.draft || parsed.prerelease {
        return Ok(None);
    }
    let version = SemVer::parse_tag(&parsed.tag_name)?;
    if version <= current_version {
        return Ok(None);
    }
    if dismissed_version.is_some_and(|dismissed| version <= dismissed) {
        return Ok(None);
    }

    let expected_exe = format!("Synk-{version}-setup.exe");
    let expected_sig = format!("Synk-{version}-setup.exe.sig");

    let exe = parsed
        .assets
        .iter()
        .find(|a| a.name == expected_exe)
        .ok_or_else(|| format!("release {version} has no installer asset {expected_exe:?}"))?;
    let sig = parsed
        .assets
        .iter()
        .find(|a| a.name == expected_sig)
        .ok_or_else(|| format!("release {version} has no signature asset {expected_sig:?}"))?;

    if exe.size == 0 || exe.size > MAX_INSTALLER_BYTES {
        return Err(format!(
            "installer asset size {} is outside 1..={MAX_INSTALLER_BYTES}",
            exe.size
        ));
    }
    if sig.size == 0 || sig.size > MAX_SIGNATURE_BYTES {
        return Err(format!(
            "signature asset size {} is outside 1..={MAX_SIGNATURE_BYTES}",
            sig.size
        ));
    }

    let installer_url = PinnedHttpsUrl::parse(&exe.browser_download_url)?;
    let signature_url = PinnedHttpsUrl::parse(&sig.browser_download_url)?;

    let notes = sanitize_notes(parsed.body.as_deref().unwrap_or(""));

    Ok(Some(VerifiedRelease {
        version,
        notes,
        installer_url,
        installer_size: exe.size,
        signature_url,
        signature_size: sig.size,
    }))
}

fn sanitize_notes(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.len() <= MAX_NOTES_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_NOTES_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", trimmed[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_only_pinned_https_github_hosts() {
        assert_eq!(
            PinnedHttpsUrl::parse(LATEST_RELEASE_URL).unwrap().host,
            "api.github.com"
        );
        for ok in [
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
            "https://objects.githubusercontent.com/github-production-release-asset/123",
            "https://release-assets.githubusercontent.com/foo?token=bar",
            "https://GITHUB.COM:443/path",
        ] {
            assert!(PinnedHttpsUrl::parse(ok).is_ok(), "should allow {ok}");
        }

        for bad in [
            "http://github.com/EphremTil17/synk",
            "http://api.github.com/repos/EphremTil17/synk/releases/latest",
            "https://evil.com/Synk-0.5.1-setup.exe",
            "https://api.github.com.evil.com/foo",
            "https://user.githubusercontent.com/foo",
            "https://github.com@evil.com/foo",
            "https://github.com:8443/foo",
            "https://127.0.0.1/foo",
            "file:///C:/setup.exe",
        ] {
            assert!(PinnedHttpsUrl::parse(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn redirect_resolution_blocks_host_escape_and_http_downgrade() {
        let base = PinnedHttpsUrl::parse(
            "https://github.com/EphremTil17/synk/releases/download/v0.5.1/Synk-0.5.1-setup.exe",
        )
        .unwrap();
        assert_eq!(
            base.resolve_redirect("/redirected/asset")
                .unwrap()
                .to_string(),
            "https://github.com/redirected/asset"
        );
        assert_eq!(
            base.resolve_redirect("https://release-assets.githubusercontent.com/blob?a=1")
                .unwrap()
                .host,
            "release-assets.githubusercontent.com"
        );
        for bad in [
            "https://attacker.example/evil.exe",
            "http://release-assets.githubusercontent.com/blob",
            "//attacker.example/evil.exe",
            "https://raw.githubusercontent.com/evil/repo/main/setup.exe",
        ] {
            assert!(base.resolve_redirect(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn semver_compares_numerically_and_rejects_non_numeric_tags() {
        let v050 = SemVer::parse_tag("0.5.0").unwrap();
        let v051 = SemVer::parse_tag("v0.5.1").unwrap();
        let v0100 = SemVer::parse_tag("v0.10.0").unwrap();
        assert!(v051 > v050);
        assert!(v0100 > v051);
        for bad in ["0.5", "0.5.1.0", "0.5.1-rc1", "01.2.3", "0.5.1/evil", ""] {
            assert!(SemVer::parse_tag(bad).is_err(), "should reject {bad}");
        }
    }
}
