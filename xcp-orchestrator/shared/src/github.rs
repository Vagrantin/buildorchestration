//! GitHub API helpers and client functions.

use super::*;
use reqwest::{Client, RequestBuilder};
//use std::str::FromUtf8Error;
use std::time::Instant;

/// The only hosts that may receive the GitHub token.
const GITHUB_TOKEN_HOSTS: [&str; 2] = ["api.github.com", "uploads.github.com"];

/// True when `url` is HTTPS on the default port of a host allowed to receive the token.
pub fn is_github_token_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.port().is_none()
            && u.host_str()
                .is_some_and(|h| GITHUB_TOKEN_HOSTS.contains(&h))
    })
}

/// HTTP client holding the GitHub token. It only builds requests for the GitHub API hosts.
#[derive(Clone)]
pub struct GitHubClient {
    http: Client,
    auth: reqwest::header::HeaderValue,
}

impl GitHubClient {
    /// Request with the token for a GitHub API URL; any other URL fails before sending.
    pub fn request(&self, method: reqwest::Method, url: impl AsRef<str>) -> RequestBuilder {
        let url = url.as_ref();
        if is_github_token_url(url) {
            return self
                .http
                .request(method, url)
                .header(reqwest::header::AUTHORIZATION, self.auth.clone());
        }
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "unparsable-url".to_string());
        tracing::error!(
            "GitHub client refused a request to {}: not a GitHub API host",
            host
        );
        // A hostless URL makes reqwest return a builder error from send(), so nothing leaves.
        let refused = reqwest::Url::parse(&format!("github-token-refused:{}", host))
            .expect("hostless refusal URL parses");
        self.http.request(method, refused)
    }

    pub fn get(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    pub fn post(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    pub fn put(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }

    pub fn patch(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(reqwest::Method::PATCH, url)
    }

    pub fn delete(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }
}

/// Create the GitHub client. The token goes per request, never in default headers.
pub fn create_github_client(token: &str) -> Result<GitHubClient, OrchestratorError> {
    let header_err = |e: reqwest::header::InvalidHeaderValue| {
        OrchestratorError::GitHubApi("header creation".to_string(), e.to_string())
    };
    let mut auth: reqwest::header::HeaderValue =
        format!("Bearer {}", token).parse().map_err(header_err)?;
    // Keeps the token out of Debug output.
    auth.set_sensitive(true);

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "User-Agent",
        "XCP-Orchestrator-Rust-Agent".parse().map_err(header_err)?,
    );
    headers.insert(
        "Accept",
        "application/vnd.github+json".parse().map_err(header_err)?,
    );

    let http = Client::builder()
        .default_headers(headers)
        .build()
        .map_err(|e| OrchestratorError::GitHubApi("client build".to_string(), e.to_string()))?;

    Ok(GitHubClient { http, auth })
}

#[cfg(test)]
mod github_client_tests {
    use super::{create_github_client, is_github_token_url};

    #[test]
    fn token_hosts_are_only_the_github_api_hosts() {
        assert!(is_github_token_url("https://api.github.com/repos/o/r"));
        assert!(is_github_token_url(
            "https://uploads.github.com/repos/o/r/releases/1/assets?name=a.xva"
        ));
        for url in [
            "https://repo.almalinux.org/almalinux/9/isos/x86_64/CHECKSUM",
            "https://github.com/o/r/releases/download/v1/a.rpm",
            "https://objects.githubusercontent.com/x",
            "https://api.github.com.evil.example/x",
            "https://api.github.com@evil.example/x",
            "http://api.github.com/repos/o/r",
            "https://api.github.com:8443/repos/o/r",
            "api.github.com/repos/o/r",
            "",
        ] {
            assert!(!is_github_token_url(url), "{url} must not get the token");
        }
    }

    #[test]
    fn api_requests_carry_the_token() {
        let client = create_github_client("test-token").unwrap();
        let req = client.get("https://api.github.com/user").build().unwrap();
        assert_eq!(req.headers()["authorization"], "Bearer test-token");
        let req = client
            .post("https://uploads.github.com/repos/o/r/releases/1/assets?name=a")
            .build()
            .unwrap();
        assert_eq!(req.headers()["authorization"], "Bearer test-token");
    }

    #[test]
    fn other_hosts_are_refused_before_sending() {
        let client = create_github_client("test-token").unwrap();
        for url in [
            "https://repo.almalinux.org/almalinux/9/isos/x86_64/CHECKSUM",
            "https://github.com/o/r/releases/download/v1/a.rpm",
            "not a url",
        ] {
            let err = client.get(url).build().unwrap_err();
            assert!(err.is_builder(), "{url}: {err}");
            assert!(!err.to_string().contains("test-token"));
        }
    }
}

/// Parse a GitHub API response, handling errors appropriately
pub async fn parse_github_response<T: serde::de::DeserializeOwned>(
    res: reqwest::Response,
    context: &str,
) -> Result<T, OrchestratorError> {
    let status = res.status();
    let body = res
        .text()
        .await
        .map_err(|e| OrchestratorError::GitHubApi(context.to_string(), e.to_string()))?;

    if !status.is_success() {
        return Err(OrchestratorError::GitHubApi(
            format!("{} (status {})", context, status),
            body,
        ));
    }

    serde_json::from_str(&body).map_err(OrchestratorError::Json)
}

/// Fetch the HEAD SHA of a repository
pub async fn fetch_repo_head_sha(
    client: &GitHubClient,
    repo: &str,
) -> Result<String, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/commits/{}",
        OWNER, repo, DEFAULT_BRANCH
    );

    #[derive(Deserialize)]
    struct CommitResp {
        sha: String,
    }

    let resp: CommitResp = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi(format!("fetch_repo_head_sha for {}", repo), e.to_string())
        })?,
        &format!("fetch_repo_head_sha for {}", repo),
    )
    .await?;

    Ok(resp.sha)
}

/// Repo files that never feed a build: a commit touching only these is not a reason to release.
/// Deliberately narrow; a packaged file such as a CHANGELOG.md must still trigger.
pub fn is_non_build_path(path: &str) -> bool {
    const ROOT_FILES: [&str; 7] = [
        "AGENTS.md",
        "README.md",
        "CLAUDE.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "CODE_OF_CONDUCT.md",
        "LICENSE",
    ];
    ROOT_FILES.contains(&path)
        || path.starts_with("docs/")
        || path.starts_with(".github/ISSUE_TEMPLATE/")
        || path.eq_ignore_ascii_case(".github/pull_request_template.md")
}

/// Files changed between two commits, or `None` when GitHub cannot give the full list.
pub async fn fetch_changed_files(
    client: &GitHubClient,
    repo: &str,
    base: &str,
    head: &str,
) -> Result<Option<Vec<String>>, OrchestratorError> {
    #[derive(Deserialize)]
    struct File {
        filename: String,
    }
    #[derive(Deserialize)]
    struct Compare {
        status: String,
        total_commits: u64,
        #[serde(default)]
        files: Vec<File>,
    }
    let ctx = format!("fetch_changed_files for {} {}...{}", repo, base, head);
    let url = format!(
        "https://api.github.com/repos/{}/{}/compare/{}...{}",
        OWNER, repo, base, head
    );
    let cmp: Compare = parse_github_response(
        client
            .get(&url)
            .send()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(ctx.clone(), e.to_string()))?,
        &ctx,
    )
    .await?;
    // GitHub lists at most 300 files; a rewritten history is not a plain "ahead" either.
    if cmp.status != "ahead"
        || cmp.total_commits == 0
        || cmp.files.is_empty()
        || cmp.files.len() >= 300
    {
        return Ok(None);
    }
    Ok(Some(cmp.files.into_iter().map(|f| f.filename).collect()))
}

/// True only when `head` differs from `base` by non-build files alone (`is_non_build_path`).
/// Any doubt (empty base, API error, truncated list) answers false, so the change counts.
pub async fn only_non_build_changes(
    client: &GitHubClient,
    repo: &str,
    base: &str,
    head: &str,
) -> bool {
    if base.is_empty() || base == head {
        return false;
    }
    match fetch_changed_files(client, repo, base, head).await {
        Ok(Some(files)) if files.iter().all(|f| is_non_build_path(f)) => {
            tracing::info!(
                "{}: only non-build files changed since {} ({}), not a reason to release",
                repo,
                &base[..base.len().min(7)],
                files.join(", ")
            );
            true
        }
        Ok(_) => false,
        Err(e) => {
            tracing::warn!(
                "{}: could not list changes since {} ({}); treating as a change",
                repo,
                base,
                e
            );
            false
        }
    }
}

/// Delete a tag, used to roll back a tag whose build could not be started.
pub async fn delete_tag(
    client: &GitHubClient,
    repo: &str,
    tag: &str,
) -> Result<(), OrchestratorError> {
    let ctx = format!("delete_tag {} on {}", tag, repo);
    let url = format!(
        "https://api.github.com/repos/{}/{}/git/refs/tags/{}",
        OWNER, repo, tag
    );
    let res = client
        .delete(&url)
        .send()
        .await
        .map_err(|e| OrchestratorError::GitHubApi(ctx.clone(), e.to_string()))?;
    if res.status().is_success() {
        Ok(())
    } else {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        Err(OrchestratorError::GitHubApi(
            ctx,
            format!("{}: {}", status, body),
        ))
    }
}

/// Create and push a tag to a repository
pub async fn create_and_push_tag(
    client: &GitHubClient,
    repo: &str,
    base_tag: &str,
    sha: &str,
) -> Result<String, OrchestratorError> {
    let mut tag = base_tag.to_string();
    let mut attempt = 0;
    const MAX_ATTEMPTS: u32 = 99;

    loop {
        let url = format!("https://api.github.com/repos/{}/{}/git/refs", OWNER, repo);
        let payload = serde_json::json!({
            "ref": format!("refs/tags/{}", tag),
            "sha": sha,
        });

        let res = client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(tag.clone(), e.to_string()))?;

        if res.status().is_success() {
            tracing::info!(
                "Pushed tag {} on {} (sha {})",
                tag,
                repo,
                &sha[..7.min(sha.len())]
            );
            return Ok(tag);
        }

        let status = res.status();
        let body = res
            .text()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(tag.clone(), e.to_string()))?;

        if status == 422 && body.contains("Reference already exists") {
            attempt += 1;
            if attempt >= MAX_ATTEMPTS {
                return Err(OrchestratorError::TagCreation(format!(
                    "Failed to create tag on {}: tried {} through {} (all exist), giving up",
                    repo, base_tag, tag
                )));
            }

            match next_tag_candidate(&tag) {
                Some(next) => {
                    tracing::warn!("Tag {} already exists, retrying with {}", tag, next);
                    tag = next;
                    continue;
                }
                None => {
                    return Err(OrchestratorError::TagCreation(format!(
                        "Tag {} already exists and no increment strategy applies to it",
                        tag
                    )));
                }
            }
        }

        return Err(OrchestratorError::GitHubApi(
            format!("create_and_push_tag for {}", repo),
            format!("Failed to create tag {}: {}", tag, body),
        ));
    }
}

/// One entry of a repo's release list, as far as "what was built last" needs.
#[derive(Debug, serde::Deserialize)]
pub struct ReleaseListItem {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub published_at: Option<String>,
}

/// The newest non-draft release, candidates (pre-releases) included: what was built last.
/// `releases/latest` would skip candidates, which are every build since the promotion gate (xcp-hl#154).
/// GitHub's created_at can be the tagged commit's timestamp, not publication time (xcp-hl#41).
pub fn newest_built_release(releases: &[ReleaseListItem]) -> Option<&str> {
    releases
        .iter()
        .filter(|r| !r.draft && r.published_at.is_some())
        .max_by(|a, b| a.published_at.cmp(&b.published_at))
        .map(|r| r.tag_name.as_str())
}

/// Fetch the newest built release of a repo (see `newest_built_release`) and
/// resolve its tag to a commit SHA. Returns `Ok(None)` when the repo has no releases yet.
///
/// This is the ground truth for "what did we last build successfully" — unlike
/// the local version-state files it survives state loss and failed runs.
pub async fn fetch_latest_release_ref(
    client: &GitHubClient,
    repo: &str,
) -> Result<Option<(String, String)>, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases?per_page=30",
        OWNER, repo
    );
    let res = client.get(&url).send().await.map_err(|e| {
        OrchestratorError::GitHubApi(format!("latest release for {}", repo), e.to_string())
    })?;
    let releases: Vec<ReleaseListItem> =
        parse_github_response(res, &format!("fetch_latest_release_ref for {}", repo)).await?;
    if releases
        .iter()
        .any(|r| !r.draft && r.published_at.is_none())
    {
        return Err(OrchestratorError::VersionFormat(format!(
            "published release of {} has no published_at timestamp",
            repo
        )));
    }
    let Some(tag) = newest_built_release(&releases) else {
        return Ok(None);
    };
    let sha = fetch_tag_commit_sha(client, repo, tag).await?;
    Ok(Some((tag.to_string(), sha)))
}

/// Resolve a tag name to the commit SHA it points at, dereferencing annotated
/// tags (the agents push lightweight tags, so the extra hop is a fallback).
pub async fn fetch_tag_commit_sha(
    client: &GitHubClient,
    repo: &str,
    tag: &str,
) -> Result<String, OrchestratorError> {
    #[derive(Deserialize)]
    struct RefObject {
        sha: String,
        #[serde(rename = "type")]
        object_type: String,
    }
    #[derive(Deserialize)]
    struct RefResp {
        object: RefObject,
    }

    let url = format!(
        "https://api.github.com/repos/{}/{}/git/ref/tags/{}",
        OWNER, repo, tag
    );
    let resp: RefResp = parse_github_response(
        client
            .get(&url)
            .send()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(tag.to_string(), e.to_string()))?,
        &format!("fetch_tag_commit_sha for {} on {}", tag, repo),
    )
    .await?;

    if resp.object.object_type != "tag" {
        return Ok(resp.object.sha);
    }

    let deref_url = format!(
        "https://api.github.com/repos/{}/{}/git/tags/{}",
        OWNER, repo, resp.object.sha
    );
    let deref: RefResp = parse_github_response(
        client
            .get(&deref_url)
            .send()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(tag.to_string(), e.to_string()))?,
        &format!("dereference annotated tag {} on {}", tag, repo),
    )
    .await?;
    Ok(deref.object.sha)
}

/// An uploaded release asset.
#[derive(Deserialize, Debug, Clone)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

/// A published release, trimmed to what the agents need to decide whether an
/// artefact already exists.
#[derive(Deserialize, Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
    /// Release notes. GitHub sends `null` for a release created without a
    /// body, which `serde(default)` alone does not cover: it only fills in a
    /// missing key, so an explicit null still fails the String deserialize.
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub body: String,
    /// Drafts are listed only to the token's owner; a draft is never a published image.
    #[serde(default)]
    pub draft: bool,
}

/// Deserialize a nullable JSON string as `String`, mapping null to empty.
fn null_as_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// List a repo's releases, newest first.
pub async fn fetch_releases(
    client: &GitHubClient,
    repo: &str,
    per_page: u8,
) -> Result<Vec<ReleaseInfo>, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases?per_page={}",
        OWNER, repo, per_page
    );
    parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi(format!("releases for {}", repo), e.to_string())
        })?,
        &format!("fetch_releases for {}", repo),
    )
    .await
}

/// Parse a `v{version}-ce{N}` tag (xolite-ce, xcp-ng-ce-iso) into
/// `(version, ce_counter)`, e.g. `v0.21.0-ce6` → `("0.21.0", 6)`.
pub fn parse_ce_tag(tag: &str) -> Option<(String, u32)> {
    let body = tag.strip_prefix('v')?;
    let ce_pos = body.rfind("-ce")?;
    let counter: u32 = body[ce_pos + 3..].parse().ok()?;
    let version = &body[..ce_pos];
    if version.is_empty() {
        return None;
    }
    Some((version.to_string(), counter))
}

/// Parse a plain xoa-proxy tag `v{X.Y.Z}` or `v{X.Y.Z.N}` into
/// `(version, counter)`, e.g. `v0.1.1` → `("0.1.1", 0)`, `v0.1.1.3` → `("0.1.1", 3)`.
pub fn parse_plain_version_tag(tag: &str) -> Option<(String, u32)> {
    let segments: Vec<&str> = tag.strip_prefix('v')?.split('.').collect();
    if !segments
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    match segments.len() {
        3 => Some((segments.join("."), 0)),
        4 => Some((segments[..3].join("."), segments[3].parse().ok()?)),
        _ => None,
    }
}

/// Compute the next tag to try when `tag` already exists on the remote.
///
/// Two tag schemes are in use:
/// - `-ceN` suffix (xolite-ce, xcp-ng-ce-iso): `v0.23.0-ce1` → `v0.23.0-ce2`
/// - plain version tags (xoa-proxy, which carries no `-ce`): a fourth numeric
///   segment acts as the collision counter, matching the PatchBump format
///   `v{version}.{counter}`: `v0.1.1` → `v0.1.1.1`, `v0.1.1.2` → `v0.1.1.3`
///
/// Returns `None` when the tag matches neither scheme.
fn next_tag_candidate(tag: &str) -> Option<String> {
    if let Some(ce_pos) = tag.rfind("-ce") {
        let (prefix, counter_str) = tag.split_at(ce_pos + 3);
        return counter_str
            .parse::<u32>()
            .ok()
            .map(|counter| format!("{}{}", prefix, counter + 1));
    }

    let segments: Vec<&str> = tag.strip_prefix('v')?.split('.').collect();
    if !segments
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    match segments.len() {
        3 => Some(format!("{}.1", tag)),
        4 => {
            let counter: u32 = segments[3].parse().ok()?;
            Some(format!(
                "v{}.{}.{}.{}",
                segments[0],
                segments[1],
                segments[2],
                counter + 1
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn non_build_paths_are_narrow() {
        use super::is_non_build_path;
        for p in [
            "AGENTS.md",
            "README.md",
            "LICENSE",
            "docs/automatic-updates.md",
            ".github/ISSUE_TEMPLATE/bug.yml",
            ".github/pull_request_template.md",
        ] {
            assert!(is_non_build_path(p), "{p} should not trigger a release");
        }
        for p in [
            "CHANGELOG.md",
            "SPECS/xoa-hl.spec",
            "pages/README.md",
            ".github/workflows/build.yml",
            "src/main.rs",
            "UPSTREAM_TAG",
            "LICENSE.md",
            "sub/AGENTS.md",
        ] {
            assert!(!is_non_build_path(p), "{p} must trigger a release");
        }
    }

    use super::{
        format_xoa_matrix_entry, matrix_has_entry, matrix_has_image_entry, newest_built_release,
        next_tag_candidate, parse_ce_tag, parse_pinned_xolite_tag, parse_plain_version_tag,
        parse_upstream_xo, split_leading_comments, workflow_push_runs_url, ReleaseInfo,
        ReleaseListItem, UpstreamXoPin,
    };

    #[test]
    fn xoa_matrix_entry_records_the_published_asset_and_pin() {
        let row = format_xoa_matrix_entry(
            "xoa-image-20261022-a280852",
            "v5.113.2_e281c536-ce40",
            "xoa-hl-5.113.2_e281c536-40.ga280852.xcpng8.3.el9.x86_64",
            "XOA-hl.xva",
            "2026-10-22",
        )
        .unwrap();
        assert!(row.contains("asset: \"XOA-hl.xva\""));
        assert!(row.contains("xoa_hl_version: \"v5.113.2_e281c536\""));
        assert!(row.contains("rpm_tag: \"v5.113.2_e281c536-ce40\""));
        assert!(row.contains("rpm: \"xoa-hl-5.113.2_e281c536-40.ga280852.xcpng8.3.el9.x86_64\""));
        assert!(row.contains("upstream_xo: \"5.113.2\""));
        assert!(matrix_has_image_entry(&row, "xoa-image-20261022-a280852"));
        assert!(!matrix_has_image_entry(&row, "xoa-image-20261022-a28085"));
    }

    #[test]
    fn xoa_matrix_entry_rejects_unsafe_or_unpinned_values() {
        for (tag, rpm, asset) in [
            ("xoa-image-20261022-a280852", "v5.113.2-ce40", "XOA-hl.xva"),
            (
                "xoa-image-20261022-a280852",
                "v5.113.2_e281c536-ce40",
                "bad\".xva",
            ),
            (
                "xoa-image-20261022-a280852",
                "v5.113.2_e281c536-ce40",
                "notes.txt",
            ),
        ] {
            assert!(format_xoa_matrix_entry(
                tag,
                rpm,
                "xoa-hl-5.113.2_e281c536-40.gsha.x86_64",
                asset,
                "2026-10-22"
            )
            .is_err());
        }
        assert!(format_xoa_matrix_entry(
            "xoa-image-20261022-a280852",
            "v5.113.2_e281c536-ce40",
            "bad\"rpm",
            "XOA-hl.xva",
            "2026-10-22"
        )
        .is_err());
    }

    /// GitHub sends `"body": null` for a release created without notes (every
    /// xoa-hl ce release is one), which used to abort the whole release list.
    #[test]
    fn release_body_accepts_null_missing_and_string() {
        let null_body = r#"{"tag_name":"v1-ce1","html_url":"u","assets":[],"body":null}"#;
        let r: ReleaseInfo = serde_json::from_str(null_body).expect("null body must parse");
        assert_eq!(r.body, "");

        let no_body = r#"{"tag_name":"v1-ce1","html_url":"u","assets":[]}"#;
        let r: ReleaseInfo = serde_json::from_str(no_body).expect("missing body must parse");
        assert_eq!(r.body, "");

        let with_body = r#"{"tag_name":"v1-ce1","html_url":"u","assets":[],"body":"notes"}"#;
        let r: ReleaseInfo = serde_json::from_str(with_body).expect("string body must parse");
        assert_eq!(r.body, "notes");
    }

    #[test]
    fn ce_tags_parse() {
        assert_eq!(parse_ce_tag("v0.21.0-ce6"), Some(("0.21.0".to_string(), 6)));
        assert_eq!(parse_ce_tag("v8.3-ce9"), Some(("8.3".to_string(), 9)));
        assert_eq!(parse_ce_tag("v0.1.1"), None);
        assert_eq!(parse_ce_tag("v-ce3"), None);
        assert_eq!(parse_ce_tag("v1-cebad"), None);
    }

    #[test]
    fn xoa_hl_ce_tags_parse_and_legacy_tags_do_not() {
        assert_eq!(
            parse_ce_tag("v5.113.2_e281c536-ce7"),
            Some(("5.113.2_e281c536".to_string(), 7))
        );
        // Legacy tags still listed on xoa-hl must never be read as ce releases.
        assert_eq!(parse_ce_tag("v5.113.2_e281c536"), None);
        assert_eq!(parse_ce_tag("xoa-image-20260713-cb65556"), None);
    }

    #[test]
    fn upstream_xo_pin_parses() {
        let content = "# Upstream xen-orchestra pin. Shell-sourceable.\n\
                       # 5.113.2, last XO 5.x release (2025-12-09).\n\
                       XO_COMMIT=e281c536d3b1e97ccfb3b0826f91b7dbb6c4478c\n\
                       XO_VERSION=5.113.2\n";
        let pin = parse_upstream_xo(content).expect("pin parses");
        assert_eq!(pin.xo_version, "5.113.2");
        assert_eq!(pin.xo_commit, "e281c536d3b1e97ccfb3b0826f91b7dbb6c4478c");
        assert_eq!(pin.version_string(), "5.113.2_e281c536");
    }

    #[test]
    fn upstream_xo_pin_accepts_quotes_and_ignores_unknown_keys() {
        let content = "XO_VERSION=\"5.114.0\"\nOTHER=x\nXO_COMMIT='abcdef0123456789'\n";
        assert_eq!(
            parse_upstream_xo(content),
            Some(UpstreamXoPin {
                xo_version: "5.114.0".to_string(),
                xo_commit: "abcdef0123456789".to_string(),
            })
        );
    }

    #[test]
    fn upstream_xo_pin_rejects_incomplete_files() {
        assert_eq!(parse_upstream_xo(""), None);
        assert_eq!(parse_upstream_xo("XO_VERSION=5.113.2\n"), None);
        assert_eq!(parse_upstream_xo("XO_COMMIT=e281c536d3b1e97c\n"), None);
        // A commit too short to slice an 8-character prefix from.
        assert_eq!(
            parse_upstream_xo("XO_VERSION=5.113.2\nXO_COMMIT=e281\n"),
            None
        );
    }

    #[test]
    fn plain_version_tags_parse() {
        assert_eq!(
            parse_plain_version_tag("v0.1.1"),
            Some(("0.1.1".to_string(), 0))
        );
        assert_eq!(
            parse_plain_version_tag("v0.1.1.3"),
            Some(("0.1.1".to_string(), 3))
        );
        assert_eq!(parse_plain_version_tag("v0.21.0-ce6"), None);
        assert_eq!(parse_plain_version_tag("v5.113.2_e281c536"), None);
        assert_eq!(parse_plain_version_tag("v0.1"), None);
    }

    #[test]
    fn ce_suffix_increments() {
        assert_eq!(
            next_tag_candidate("v0.23.0-ce1").as_deref(),
            Some("v0.23.0-ce2")
        );
        assert_eq!(
            next_tag_candidate("v8.3-ce12").as_deref(),
            Some("v8.3-ce13")
        );
    }

    #[test]
    fn plain_version_gains_counter_segment() {
        assert_eq!(next_tag_candidate("v0.1.1").as_deref(), Some("v0.1.1.1"));
    }

    #[test]
    fn counter_segment_increments() {
        assert_eq!(next_tag_candidate("v0.1.1.2").as_deref(), Some("v0.1.1.3"));
    }

    #[test]
    fn unrecognized_schemes_return_none() {
        assert_eq!(next_tag_candidate("release-foo"), None);
        assert_eq!(next_tag_candidate("v1-cebad"), None);
        assert_eq!(next_tag_candidate("v8.3-ce202605.5"), None);
        assert_eq!(next_tag_candidate("v0.1"), None);
    }

    #[test]
    fn pinned_xolite_tags_parse() {
        assert_eq!(
            parse_pinned_xolite_tag("xo-lite-v0.21.0\n"),
            Some("0.21.0".to_string())
        );
        assert_eq!(
            parse_pinned_xolite_tag("  xo-lite-v0.23.0  "),
            Some("0.23.0".to_string())
        );
        assert_eq!(parse_pinned_xolite_tag(""), None);
        assert_eq!(parse_pinned_xolite_tag("xo-lite-v"), None);
        assert_eq!(parse_pinned_xolite_tag("v0.21.0"), None);
        assert_eq!(parse_pinned_xolite_tag("xo-server-v5.113.2"), None);
    }

    #[test]
    fn leading_comment_block_is_kept_above_new_entries() {
        let yaml = "# schema\n# docs\n- iso_version: \"v8.3-ce17\"\n";
        let (header, entries) = split_leading_comments(yaml);
        assert_eq!(header, "# schema\n# docs\n");
        assert_eq!(entries, "- iso_version: \"v8.3-ce17\"\n");
    }

    #[test]
    fn comments_between_entries_stay_with_the_entries() {
        let yaml = "# head\n- a: 1\n# mid\n- b: 2\n";
        let (header, entries) = split_leading_comments(yaml);
        assert_eq!(header, "# head\n");
        assert_eq!(entries, "- a: 1\n# mid\n- b: 2\n");
    }

    #[test]
    fn newest_built_release_counts_candidates_but_not_drafts() {
        let r = |t: &str, draft: bool, at: &str| ReleaseListItem {
            tag_name: t.to_string(),
            draft,
            published_at: Some(at.to_string()),
        };
        let list = [
            r("v0.1.2", false, "2026-09-29T19:00:00Z"),
            r("v0.1.3", false, "2026-10-01T19:00:00Z"),
            r("v0.1.4", true, "2026-10-02T19:00:00Z"),
        ];
        assert_eq!(newest_built_release(&list), Some("v0.1.3"));
        assert_eq!(newest_built_release(&[]), None);
    }

    #[test]
    fn newest_built_release_uses_publication_order_even_when_list_order_is_wrong() {
        let list = [
            ReleaseListItem {
                tag_name: "early".into(),
                draft: false,
                published_at: Some("2026-08-19T11:34:29Z".into()),
            },
            ReleaseListItem {
                tag_name: "newest".into(),
                draft: false,
                published_at: Some("2026-08-19T13:52:52Z".into()),
            },
            ReleaseListItem {
                tag_name: "middle".into(),
                draft: false,
                published_at: Some("2026-08-19T09:45:46Z".into()),
            },
            ReleaseListItem {
                tag_name: "unpublished".into(),
                draft: true,
                published_at: None,
            },
        ];
        assert_eq!(newest_built_release(&list), Some("newest"));
    }

    #[test]
    fn matrix_entry_is_found_by_exact_tag_only() {
        let yaml = "# schema: iso_version: \"v8.3-ce41\"\n- iso_version: \"v8.3-ce41\"\n  build_date: \"2026-09-30\"\n";
        assert!(matrix_has_entry(yaml, "v8.3-ce41"));
        assert!(!matrix_has_entry(yaml, "v8.3-ce4"));
        assert!(!matrix_has_entry(
            "# iso_version: \"v8.3-ce41\"\n",
            "v8.3-ce41"
        ));
    }

    #[test]
    fn file_without_leading_comments_is_unchanged() {
        let (header, entries) = split_leading_comments("- a: 1\n");
        assert_eq!(header, "");
        assert_eq!(entries, "- a: 1\n");
    }

    #[test]
    fn tag_run_lookup_is_scoped_to_one_workflow() {
        assert_eq!(
            workflow_push_runs_url("xolite-ce", "build-xolite-ce.yml"),
            "https://api.github.com/repos/Vagrantin/xolite-ce/actions/workflows/build-xolite-ce.yml/runs?event=push&per_page=5"
        );
    }
}

/// Only this workflow's push runs: secret-scan also runs on tag push and must not stand in for the build.
fn workflow_push_runs_url(repo: &str, workflow_file: &str) -> String {
    format!(
        "https://api.github.com/repos/{}/{}/actions/workflows/{}/runs?event=push&per_page=5",
        OWNER, repo, workflow_file
    )
}

/// Locate the run of `workflow_file` triggered by pushing `tag`.
pub async fn locate_tag_triggered_run(
    client: &GitHubClient,
    repo: &str,
    workflow_file: &str,
    tag: &str,
    trigger_marker: DateTime<Utc>,
) -> Result<(u64, String), OrchestratorError> {
    let check_url = workflow_push_runs_url(repo, workflow_file);
    let timeout_limit = Instant::now() + Duration::from_secs(180);

    while Instant::now() < timeout_limit {
        tokio::time::sleep(Duration::from_secs(6)).await;
        let response: GHRunsResponse = parse_github_response(
            client
                .get(&check_url)
                .send()
                .await
                .map_err(|e| OrchestratorError::GitHubApi(tag.to_string(), e.to_string()))?,
            &format!("locate_tag_triggered_run for {} on {}", tag, repo),
        )
        .await?;

        for run in response.workflow_runs {
            let branch_matches = run.head_branch.as_deref() == Some(tag);
            let time_matches = run.created_at >= (trigger_marker - Duration::from_secs(5));
            if branch_matches || (run.head_branch.is_none() && time_matches) {
                return Ok((run.id, run.html_url));
            }
        }
    }

    Err(OrchestratorError::WorkflowRunNotFound(format!(
        "Timeout waiting for a {} run for tag {} in repo {}",
        workflow_file, tag, repo
    )))
}

/// Locate a workflow run triggered by a `workflow_dispatch` API call.
///
/// Unlike `locate_tag_triggered_run` (which matches on `head_branch` for
/// tag-push events), `workflow_dispatch` runs are filed under
/// `event=workflow_dispatch` and carry no tag to match against — so the only
/// reliable signal is `created_at` relative to the moment we dispatched.
pub async fn locate_dispatch_triggered_run(
    client: &GitHubClient,
    repo: &str,
    trigger_marker: DateTime<Utc>,
) -> Result<(u64, String), OrchestratorError> {
    let check_url = format!(
        "https://api.github.com/repos/{}/{}/actions/runs?event=workflow_dispatch&per_page=10",
        OWNER, repo
    );
    let timeout_limit = Instant::now() + Duration::from_secs(180);

    while Instant::now() < timeout_limit {
        tokio::time::sleep(Duration::from_secs(6)).await;
        let response: GHRunsResponse = parse_github_response(
            client
                .get(&check_url)
                .send()
                .await
                .map_err(|e| OrchestratorError::GitHubApi(repo.to_string(), e.to_string()))?,
            &format!("locate_dispatch_triggered_run for {}", repo),
        )
        .await?;

        for run in response.workflow_runs {
            if run.created_at >= (trigger_marker - Duration::from_secs(5)) {
                return Ok((run.id, run.html_url));
            }
        }
    }

    Err(OrchestratorError::WorkflowRunNotFound(format!(
        "Timeout waiting for workflow_dispatch-triggered run in repo {}",
        repo
    )))
}

/// Dispatch a workflow via the `workflow_dispatch` API.
///
/// `git_ref` may be a branch or a tag — dispatching on a tag makes
/// `github.ref_name` inside the run resolve to that tag, which the ISO
/// workflow relies on to derive its release version.
pub async fn dispatch_workflow(
    client: &GitHubClient,
    repo: &str,
    workflow_file: &str,
    git_ref: &str,
    inputs: serde_json::Value,
) -> Result<(), OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/actions/workflows/{}/dispatches",
        OWNER, repo, workflow_file
    );
    let payload = serde_json::json!({ "ref": git_ref, "inputs": inputs });

    let res = client.post(&url).json(&payload).send().await.map_err(|e| {
        OrchestratorError::GitHubApi(format!("dispatch_workflow for {}", repo), e.to_string())
    })?;

    // workflow_dispatch returns 204 No Content on success
    if res.status() != reqwest::StatusCode::NO_CONTENT {
        let code = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(OrchestratorError::GitHubApi(
            format!("dispatch_workflow for {}", repo),
            format!("workflow_dispatch returned {} — {}", code, body),
        ));
    }

    tracing::info!("Dispatched {} on {} (ref {})", workflow_file, repo, git_ref);
    Ok(())
}

/// Run states that still hold the repo's build pipeline busy.
const ACTIVE_RUN_STATUSES: [&str; 3] = ["queued", "in_progress", "waiting"];

/// URLs of the runs of `repo` (any workflow) that are queued or in progress.
pub async fn list_active_runs(
    client: &GitHubClient,
    repo: &str,
) -> Result<Vec<String>, OrchestratorError> {
    let mut urls = Vec::new();
    for status in ACTIVE_RUN_STATUSES {
        let url = format!(
            "https://api.github.com/repos/{}/{}/actions/runs?status={}&per_page=20",
            OWNER, repo, status
        );
        let response: GHRunsResponse = parse_github_response(
            client.get(&url).send().await.map_err(|e| {
                OrchestratorError::GitHubApi(
                    format!("list_active_runs for {}", repo),
                    e.to_string(),
                )
            })?,
            &format!("list_active_runs for {} ({})", repo, status),
        )
        .await?;
        urls.extend(response.workflow_runs.into_iter().map(|r| r.html_url));
    }
    Ok(urls)
}

/// Query the conclusion of a workflow run
pub async fn query_run_conclusion(
    client: &GitHubClient,
    repo: &str,
    run_id: u64,
) -> Result<String, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/actions/runs/{}",
        OWNER, repo, run_id
    );
    let run: GHRun = parse_github_response(
        client
            .get(&url)
            .send()
            .await
            .map_err(|e| OrchestratorError::GitHubApi(run_id.to_string(), e.to_string()))?,
        "query_run_conclusion",
    )
    .await?;

    if run.status == "completed" {
        Ok(run.conclusion.unwrap_or_else(|| "unknown".to_string()))
    } else {
        Ok("In Progress".to_string())
    }
}

/// Fetch the latest upstream XO Lite tag
pub async fn fetch_latest_upstream_xolite_tag(
    client: &GitHubClient,
) -> Result<String, OrchestratorError> {
    let url = "https://api.github.com/repos/vatesfr/xen-orchestra/releases?per_page=10";
    let releases: Vec<GHRelease> = parse_github_response(
        client.get(url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi("fetch releases".to_string(), e.to_string())
        })?,
        "fetch_latest_upstream_xolite_tag",
    )
    .await?;

    releases
        .into_iter()
        .filter(|r| r.tag_name.starts_with("xo-lite-v") && !r.assets.is_empty())
        .find_map(|r| r.tag_name.strip_prefix("xo-lite-v").map(String::from))
        .ok_or_else(|| {
            OrchestratorError::VersionFormat(
                "No released xo-lite-v* tag with assets found upstream".to_string(),
            )
        })
}

/// Fetch the upstream XO Lite version from package.json
pub async fn fetch_upstream_xolite_version(
    client: &GitHubClient,
    upstream_tag: &str,
) -> Result<String, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/vatesfr/xen-orchestra/contents/@xen-orchestra/lite/package.json?ref=xo-lite-v{}",
        upstream_tag
    );

    #[derive(Deserialize)]
    struct ContentResp {
        content: String,
    }

    let resp: ContentResp =
        parse_github_response(
            client.get(&url).send().await.map_err(|e| {
                OrchestratorError::GitHubApi(upstream_tag.to_string(), e.to_string())
            })?,
            &format!(
                "fetch_upstream_xolite_version for tag xo-lite-v{}",
                upstream_tag
            ),
        )
        .await?;

    use base64::{engine::general_purpose, Engine as _};
    let cleaned: String = resp
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let decoded = general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?;
    let pkg: serde_json::Value =
        serde_json::from_slice(&decoded).map_err(OrchestratorError::Json)?;

    Ok(pkg["version"]
        .as_str()
        .ok_or_else(|| {
            OrchestratorError::VersionFormat("package.json missing version field".into())
        })?
        .to_string())
}

/// Parse the contents of xolite-ce's UPSTREAM_TAG pin file into the bare
/// version part of the tag ("xo-lite-v0.21.0" -> "0.21.0").
pub fn parse_pinned_xolite_tag(content: &str) -> Option<String> {
    let version = content.trim().strip_prefix("xo-lite-v")?;
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

/// Fetch a UTF-8 text file from the default branch of `repo` over the contents
/// API. Returns `Ok(None)` when the file does not exist, so callers can treat a
/// missing pin file as "not pinned" rather than as an error.
pub async fn fetch_repo_text_file(
    client: &GitHubClient,
    repo: &str,
    path: &str,
) -> Result<Option<String>, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}?ref={}",
        OWNER, repo, path, DEFAULT_BRANCH
    );
    let res = client.get(&url).send().await.map_err(|e| {
        OrchestratorError::GitHubApi(format!("fetch {} from {}", path, repo), e.to_string())
    })?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let file: GHFileContent =
        parse_github_response(res, &format!("fetch_repo_text_file {}@{}", repo, path)).await?;

    use base64::{engine::general_purpose, Engine as _};
    let cleaned: String = file
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let decoded = general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?;
    String::from_utf8(decoded).map(Some).map_err(|e| {
        OrchestratorError::VersionFormat(format!("{} in {} is not UTF-8: {}", path, repo, e))
    })
}

/// Fetch the pinned upstream XO Lite tag from the UPSTREAM_TAG file at the root
/// of the xolite-ce repo. Returns Ok(None) when the pin file does not exist so
/// callers can fall back to the latest upstream release.
pub async fn fetch_pinned_xolite_tag(
    client: &GitHubClient,
) -> Result<Option<String>, OrchestratorError> {
    let content = match fetch_repo_text_file(client, "xolite-ce", "UPSTREAM_TAG").await? {
        Some(c) => c,
        None => return Ok(None),
    };

    parse_pinned_xolite_tag(&content).map(Some).ok_or_else(|| {
        OrchestratorError::VersionFormat(format!(
            "UPSTREAM_TAG does not contain an xo-lite-v* tag: {:?}",
            content.trim()
        ))
    })
}

/// Length of the upstream commit prefix xoa-hl stamps into its version string.
pub const XO_SHORT_SHA_LEN: usize = 8;

/// The upstream xen-orchestra pin committed in xoa-hl's `UPSTREAM_XO` file.
/// It is the version oracle for xoa-hl: builds only move when it is bumped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamXoPin {
    /// Upstream release version, e.g. "5.113.2".
    pub xo_version: String,
    /// Full upstream commit the release is built from.
    pub xo_commit: String,
}

impl UpstreamXoPin {
    /// Version string xoa-hl builds stamp: `{XO_VERSION}_{XO_COMMIT:0:8}`,
    /// e.g. "5.113.2_e281c536". It is the version half of the `-ceN` tags.
    pub fn version_string(&self) -> String {
        let short: String = self.xo_commit.chars().take(XO_SHORT_SHA_LEN).collect();
        format!("{}_{}", self.xo_version, short)
    }
}

/// Parse xoa-hl's shell-sourceable `UPSTREAM_XO` pin file. Comments and blank
/// lines are skipped; unknown keys are ignored. Returns `None` unless both
/// `XO_VERSION` and a commit of at least 8 characters are present.
pub fn parse_upstream_xo(content: &str) -> Option<UpstreamXoPin> {
    let mut xo_version: Option<String> = None;
    let mut xo_commit: Option<String> = None;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // Shell-sourceable file: an unquoted value ends at the first space.
        let value = value.split_whitespace().next().unwrap_or("");
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        match key.trim() {
            "XO_VERSION" => xo_version = Some(value.to_string()),
            "XO_COMMIT" => xo_commit = Some(value.to_string()),
            _ => {}
        }
    }

    let xo_version = xo_version.filter(|v| !v.is_empty())?;
    let xo_commit = xo_commit.filter(|c| c.len() >= XO_SHORT_SHA_LEN)?;
    Some(UpstreamXoPin {
        xo_version,
        xo_commit,
    })
}

/// Read xoa-hl's `UPSTREAM_XO` pin, the version oracle for its RPM releases.
pub async fn fetch_xoa_hl_upstream_pin(
    client: &GitHubClient,
) -> Result<UpstreamXoPin, OrchestratorError> {
    let content = fetch_repo_text_file(client, "xoa-hl", "UPSTREAM_XO")
        .await?
        .ok_or_else(|| {
            OrchestratorError::VersionFormat("xoa-hl has no UPSTREAM_XO pin file".to_string())
        })?;

    parse_upstream_xo(&content).ok_or_else(|| {
        OrchestratorError::VersionFormat(format!(
            "UPSTREAM_XO does not define XO_VERSION and XO_COMMIT: {:?}",
            content.trim()
        ))
    })
}

/// Fetch the release published on `tag`. Returns `Ok(None)` when no release
/// carries that tag yet, which is the normal state while CI is still building.
pub async fn fetch_release_by_tag(
    client: &GitHubClient,
    repo: &str,
    tag: &str,
) -> Result<Option<ReleaseInfo>, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/tags/{}",
        OWNER, repo, tag
    );
    let res = client.get(&url).send().await.map_err(|e| {
        OrchestratorError::GitHubApi(format!("release {} of {}", tag, repo), e.to_string())
    })?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    parse_github_response(res, &format!("fetch_release_by_tag for {}@{}", repo, tag))
        .await
        .map(Some)
}

/// Fetch xoa-proxy version from Cargo.toml
pub async fn fetch_xoa_proxy_version(client: &GitHubClient) -> Result<String, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/xoa-proxy/contents/Cargo.toml?ref={}",
        OWNER, DEFAULT_BRANCH
    );
    let cargo_content: GHFileContent = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi("fetch Cargo.toml".to_string(), e.to_string())
        })?,
        "decide_xoa_proxy_bump Cargo.toml",
    )
    .await?;

    use base64::{engine::general_purpose, Engine as _};
    let cleaned: String = cargo_content
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let cargo_toml_bytes = general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?;
    let cargo_toml = String::from_utf8(cargo_toml_bytes).map_err(OrchestratorError::FromUtf8)?;

    cargo_toml
        .lines()
        .find(|line| line.starts_with("version"))
        .and_then(|line| line.split('"').nth(1).map(|v| v.to_string()))
        .ok_or_else(|| {
            OrchestratorError::VersionFormat("Could not parse version from Cargo.toml".into())
        })
}

/// Split a YAML document into its leading comment block and the rest.
///
/// `releases.yml` opens with a comment documenting the entry schema, and new
/// entries are prepended newest-first, so they have to land *after* that block,
/// not above it.
pub fn split_leading_comments(yaml: &str) -> (String, &str) {
    let offset = yaml
        .split_inclusive('\n')
        .take_while(|line| {
            let t = line.trim_start();
            t.is_empty() || t.starts_with('#')
        })
        .map(|line| line.len())
        .sum();
    (yaml[..offset].to_string(), &yaml[offset..])
}

/// Name of the RPM published on `repo`'s release `tag`, as `rpm -q` prints it
/// (the asset name without the `.rpm` suffix, e.g.
/// `xoa-proxy-0.1.1.8-55.gc525575.static.x86_64`).
///
/// The release tag alone does not say which package version landed on a host:
/// the tag maps to a version, but the RPM release field carries the CI run and
/// source commit. The matrix records both so an installed host can be matched
/// back to a row.
pub async fn fetch_release_rpm_name(
    client: &GitHubClient,
    repo: &str,
    tag: &str,
) -> Result<String, OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/tags/{}",
        OWNER, repo, tag
    );
    let release: ReleaseInfo = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi(format!("release {} of {}", tag, repo), e.to_string())
        })?,
        &format!("fetch_release_rpm_name for {}@{}", repo, tag),
    )
    .await?;

    release
        .assets
        .iter()
        .find_map(|a| a.name.strip_suffix(".rpm"))
        .map(|n| n.to_string())
        .ok_or_else(|| {
            OrchestratorError::VersionFormat(format!("no .rpm asset on {} release {}", repo, tag))
        })
}

/// The ISO release body records the exact xcp-hl-release asset selected by
/// build-iso.yml. Older ISO releases have no such provenance; never infer it
/// from today's `/releases/latest`, which may point to a different RPM.
pub fn parse_iso_release_rpm_provenance(
    body: &str,
) -> Result<Option<(String, String)>, OrchestratorError> {
    fn field<'a>(body: &'a str, label: &str) -> Option<&'a str> {
        body.lines()
            .find_map(|line| line.strip_prefix(label))
            .and_then(|value| value.trim().strip_prefix('`'))
            .and_then(|value| value.strip_suffix('`'))
            .filter(|value| !value.is_empty() && !value.contains('`'))
    }
    let tag = field(body, "xcp-hl-release tag: ");
    let rpm = field(body, "xcp-hl-release RPM: ");
    match (tag, rpm) {
        (None, None) => Ok(None),
        (Some(tag), Some(rpm)) if rpm.starts_with("xcp-hl-release-") && rpm.ends_with(".rpm") => {
            Ok(Some((
                tag.to_string(),
                rpm.trim_end_matches(".rpm").to_string(),
            )))
        }
        _ => Err(OrchestratorError::VersionFormat(
            "ISO release has incomplete or invalid xcp-hl-release RPM provenance".into(),
        )),
    }
}

#[cfg(test)]
mod iso_rpm_provenance_tests {
    use super::parse_iso_release_rpm_provenance;

    #[test]
    fn records_exact_asset_and_omits_legacy_releases() {
        assert_eq!(
            parse_iso_release_rpm_provenance("Old release").unwrap(),
            None
        );
        assert_eq!(
            parse_iso_release_rpm_provenance("xcp-hl-release tag: `v8.3-ce3`\nxcp-hl-release RPM: `xcp-hl-release-8.3-3.noarch.rpm`\n").unwrap(),
            Some(("v8.3-ce3".into(), "xcp-hl-release-8.3-3.noarch".into()))
        );
        assert!(parse_iso_release_rpm_provenance("xcp-hl-release tag: `v8.3-ce3`").is_err());
    }
}

pub async fn fetch_iso_release_rpm_provenance(
    client: &GitHubClient,
    iso_tag: &str,
) -> Result<Option<(String, String)>, OrchestratorError> {
    let release = fetch_release_by_tag(client, "xcp-ng-ce-iso", iso_tag)
        .await?
        .ok_or_else(|| {
            OrchestratorError::VersionFormat(format!("ISO release {} not published", iso_tag))
        })?;
    let provenance = parse_iso_release_rpm_provenance(&release.body)?;
    if let Some((ref tag, ref rpm)) = provenance {
        let actual = fetch_release_rpm_name(client, "xcp-hl", tag).await?;
        if actual != *rpm {
            return Err(OrchestratorError::VersionFormat(format!(
                "ISO {} records xcp-hl-release {} but release {} has {}",
                iso_tag, rpm, tag, actual
            )));
        }
    }
    Ok(provenance)
}

/// Append an entry to the release matrix
// One argument per matrix column.
#[allow(clippy::too_many_arguments)]
pub async fn append_release_matrix_entry(
    client: &GitHubClient,
    iso_tag: &str,
    xolite_version: &str,
    xolite_upstream: &str,
    xolite_rpm: &str,
    xoa_proxy_version: &str,
    xoa_proxy_rpm: &str,
    xcp_hl_release: Option<(&str, &str)>,
) -> Result<(), OrchestratorError> {
    use base64::{engine::general_purpose, Engine as _};

    let url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}",
        OWNER, DOCS_REPO, RELEASES_DATA_PATH
    );
    let existing: GHFileContent = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi(
                "append_release_matrix_entry GET".to_string(),
                e.to_string(),
            )
        })?,
        "append_release_matrix_entry GET",
    )
    .await?;

    let cleaned: String = existing
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let current_yaml_bytes = general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?;
    let current_yaml =
        String::from_utf8(current_yaml_bytes).map_err(OrchestratorError::FromUtf8)?;

    // Publication date, so a later backfill (--record-matrix) does not use the tag commit date.
    let date = iso_release_date(client, iso_tag).await.ok_or_else(|| {
        OrchestratorError::VersionFormat(format!("no publication date for ISO {}", iso_tag))
    })?;
    let mut new_entry = format!(
        "- iso_version: \"{iso}\"\n  build_date: \"{date}\"\n  components:\n    xolite_ce:\n      version: \"{xv}\"\n      rpm: \"{xr}\"\n      upstream: \"{xu}\"\n      upstream_url: \"https://github.com/vatesfr/xen-orchestra/releases/tag/xo-lite-v{xu}\"\n    xoa_proxy:\n      version: \"{pv}\"\n      rpm: \"{pr}\"\n",
        iso = iso_tag,
        date = date,
        xv = xolite_version,
        xr = xolite_rpm,
        xu = xolite_upstream,
        pv = xoa_proxy_version,
        pr = xoa_proxy_rpm,
    );
    if let Some((tag, rpm)) = xcp_hl_release {
        new_entry.push_str(&format!(
            "    xcp_hl_release:\n      version: \"{}\"\n      rpm: \"{}\"\n",
            tag, rpm
        ));
    }
    // The file opens with a comment block documenting the schema; entries go
    // below it, newest first.
    let updated_yaml = enrich_matrix_entry(&current_yaml, "iso_version", iso_tag, &new_entry)?;
    if updated_yaml == current_yaml {
        return Ok(());
    }

    // main is protected (PR plus a green gitleaks check), so the entry goes through a pull request.
    let message = format!("docs: record release {} in matrix", iso_tag);
    let branch = format!("release-matrix/{}", iso_tag);
    let pr = open_matrix_pr(
        client,
        &url,
        &branch,
        &message,
        &updated_yaml,
        &existing.sha,
    )
    .await?;
    let head_sha = pr["head"]["sha"].as_str().unwrap_or_default().to_string();
    let number = pr["number"].as_u64().unwrap_or_default();
    tracing::info!(
        "Opened {}/{}#{} for the release matrix entry",
        OWNER,
        DOCS_REPO,
        number
    );

    wait_for_check(
        client,
        DOCS_REPO,
        &head_sha,
        "gitleaks",
        MATRIX_CHECK_TIMEOUT,
    )
    .await?;
    merge_pr(client, DOCS_REPO, number, &message).await?;
    // The branch is only a vehicle; a failed delete leaves a stale branch, not a broken release.
    let _ = client
        .delete(format!(
            "https://api.github.com/repos/{}/{}/git/refs/heads/{}",
            OWNER, DOCS_REPO, branch
        ))
        .send()
        .await;
    tracing::info!(
        "Release matrix updated with {} via #{} (the merge triggers pages.yml)",
        iso_tag,
        number
    );
    Ok(())
}

/// Record a published XOA image in the independent image-release matrix.
/// The asset is the actual release asset name, not the temporary build VM name.
pub async fn append_xoa_release_matrix_entry(
    client: &GitHubClient,
    image_tag: &str,
    rpm_tag: &str,
    asset: &str,
) -> Result<(), OrchestratorError> {
    use base64::{engine::general_purpose, Engine as _};

    let url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}",
        OWNER, DOCS_REPO, XOA_RELEASES_DATA_PATH
    );
    let existing: GHFileContent = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi("xoa release matrix GET".into(), e.to_string())
        })?,
        "xoa release matrix GET",
    )
    .await?;
    let cleaned: String = existing
        .content
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let content = String::from_utf8(
        general_purpose::STANDARD
            .decode(cleaned)
            .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?,
    )
    .map_err(OrchestratorError::FromUtf8)?;

    let date = image_release_date(client, image_tag).await.ok_or_else(|| {
        OrchestratorError::VersionFormat(format!("no publication date for image {}", image_tag))
    })?;
    let rpm = fetch_release_rpm_name(client, "xoa-hl", rpm_tag).await?;
    let row = format_xoa_matrix_entry(image_tag, rpm_tag, &rpm, asset, &date)?;
    let updated = enrich_matrix_entry(&content, "image_tag", image_tag, &row)?;
    if updated == content {
        return Ok(());
    }
    let message = format!("docs: record XOA image {} in matrix", image_tag);
    let branch = format!("xoa-release-matrix/{}", image_tag);
    let pr = open_matrix_pr(client, &url, &branch, &message, &updated, &existing.sha).await?;
    let head_sha = pr["head"]["sha"].as_str().unwrap_or_default();
    let number = pr["number"].as_u64().unwrap_or_default();
    wait_for_check(
        client,
        DOCS_REPO,
        head_sha,
        "gitleaks",
        MATRIX_CHECK_TIMEOUT,
    )
    .await?;
    merge_pr(client, DOCS_REPO, number, &message).await?;
    let _ = client
        .delete(format!(
            "https://api.github.com/repos/{}/{}/git/refs/heads/{}",
            OWNER, DOCS_REPO, branch
        ))
        .send()
        .await;
    Ok(())
}

/// Enrich the scalar/mapping YAML emitted by the release agents without erasing
/// comments, unknown fields, or neighbouring entries. Refuse conflicting identities;
/// only the asset name may change after a canonical-asset replacement on a release.
pub fn enrich_matrix_entry(
    yaml: &str,
    key: &str,
    tag: &str,
    row: &str,
) -> Result<String, OrchestratorError> {
    let needle = format!("- {}: \"{}\"", key, tag);
    let lines: Vec<&str> = yaml.split_inclusive('\n').collect();
    let positions: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| (line.trim_end() == needle).then_some(i))
        .collect();
    if positions.len() > 1 {
        return Err(OrchestratorError::VersionFormat(format!(
            "duplicate matrix tag {}",
            tag
        )));
    }
    let Some(&start) = positions.first() else {
        let (header, entries) = split_leading_comments(yaml);
        return Ok(format!("{}{}\n{}", header, row.trim_end(), entries));
    };
    let mut end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(i, line)| line.starts_with("- ").then_some(i))
        .unwrap_or(lines.len());
    // A schema comment between rows belongs to neither entry.
    while end > start + 1 && (lines[end - 1].trim().is_empty() || lines[end - 1].starts_with('#')) {
        end -= 1;
    }
    fn fields(text: &str) -> Result<Vec<(String, String, usize)>, OrchestratorError> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut result = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                continue;
            }
            let indent = raw.len() - raw.trim_start().len();
            let line = raw.trim_start().trim_start_matches("- ");
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            while stack.last().is_some_and(|(n, _)| *n >= indent) {
                stack.pop();
            }
            let path = stack
                .iter()
                .map(|(_, k)| k.as_str())
                .chain(std::iter::once(key))
                .collect::<Vec<_>>()
                .join(".");
            if result.iter().any(|(p, _, _)| p == &path) {
                return Err(OrchestratorError::VersionFormat(format!(
                    "duplicate matrix field {}",
                    path
                )));
            }
            let value = value.trim().to_string();
            result.push((path, value.clone(), i));
            if value.is_empty() {
                stack.push((indent, key.to_string()));
            }
        }
        Ok(result)
    }
    let old_block: String = lines[start..end].concat();
    let new_fields = fields(row)?;
    let mut block: Vec<String> = old_block.lines().map(str::to_string).collect();
    let new_lines: Vec<&str> = row.lines().collect();
    for (path, value, index) in new_fields {
        let old_fields = fields(&block.join("\n"))?;
        if let Some((_, old, old_index)) = old_fields.iter().find(|(p, _, _)| p == &path) {
            if old != &value {
                if path == "asset" {
                    block[*old_index] = new_lines[index].to_string();
                } else {
                    return Err(OrchestratorError::VersionFormat(format!(
                        "matrix {} has conflicting {}: {} versus {}",
                        tag, path, old, value
                    )));
                }
            }
        } else {
            let mut insert = block.len();
            if let Some((parent, _)) = path.rsplit_once('.') {
                let (_, _, parent_index) = old_fields
                    .iter()
                    .find(|(p, _, _)| p == parent)
                    .ok_or_else(|| {
                        OrchestratorError::VersionFormat(format!(
                            "missing matrix parent {}",
                            parent
                        ))
                    })?;
                let parent_indent =
                    block[*parent_index].len() - block[*parent_index].trim_start().len();
                insert = block
                    .iter()
                    .enumerate()
                    .skip(*parent_index + 1)
                    .find_map(|(i, line)| {
                        let indent = line.len() - line.trim_start().len();
                        (!line.trim().is_empty()
                            && !line.trim_start().starts_with('#')
                            && indent <= parent_indent)
                            .then_some(i)
                    })
                    .unwrap_or(block.len());
            }
            block.insert(insert, new_lines[index].to_string());
        }
    }
    Ok(format!(
        "{}{}\n{}",
        lines[..start].concat(),
        block.join("\n"),
        lines[end..].concat()
    ))
}

#[cfg(test)]
mod matrix_enrichment_tests {
    use super::enrich_matrix_entry;

    #[test]
    fn fills_old_image_identity_without_duplicate_or_lost_annotations() {
        let old = "# schema\n- image_tag: \"image1\"\n  asset: \"qa.xva\"\n  note: \"keep\"\n# next\n- image_tag: \"image2\"\n";
        let row = "- image_tag: \"image1\"\n  asset: \"XOA-hl.xva\"\n  rpm_tag: \"rpm1\"\n  rpm: \"package1\"\n";
        let updated = enrich_matrix_entry(old, "image_tag", "image1", row).unwrap();
        assert!(updated.contains("  note: \"keep\"\n"));
        assert!(updated.contains("  rpm: \"package1\"\n# next\n- image_tag: \"image2\""));
        assert_eq!(updated.matches("- image_tag: \"image1\"").count(), 1);
        assert_eq!(
            enrich_matrix_entry(&updated, "image_tag", "image1", row).unwrap(),
            updated
        );
    }

    #[test]
    fn fills_nested_iso_component_without_changing_other_components() {
        let old = "- iso_version: \"ce1\"\n  components:\n    xoa_proxy:\n      rpm: \"proxy\"\n";
        let row = format!(
            "{}    xcp_hl_release:\n      version: \"v1\"\n      rpm: \"release1\"\n",
            old
        );
        let updated = enrich_matrix_entry(old, "iso_version", "ce1", &row).unwrap();
        assert_eq!(updated, row);
        assert_eq!(
            enrich_matrix_entry(&updated, "iso_version", "ce1", &row).unwrap(),
            row
        );
    }

    #[test]
    fn refuses_conflicting_identity_or_duplicate_rows() {
        let old = "- image_tag: \"image1\"\n  rpm: \"old\"\n";
        let row = "- image_tag: \"image1\"\n  rpm: \"different\"\n";
        assert!(enrich_matrix_entry(old, "image_tag", "image1", row).is_err());
        assert!(
            enrich_matrix_entry(&format!("{}{}", old, old), "image_tag", "image1", row).is_err()
        );
    }
}

pub fn matrix_has_image_entry(yaml: &str, tag: &str) -> bool {
    let needle = format!("image_tag: \"{}\"", tag);
    yaml.lines()
        .any(|line| line.trim_start().trim_start_matches("- ") == needle)
}

pub fn format_xoa_matrix_entry(
    image_tag: &str,
    rpm_tag: &str,
    rpm: &str,
    asset: &str,
    date: &str,
) -> Result<String, OrchestratorError> {
    // These values are written into YAML and URLs: refuse unexpected syntax.
    let safe = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    let version = rpm_tag
        .strip_prefix('v')
        .and_then(|s| s.rsplit_once("-ce"))
        .filter(|(_, counter)| !counter.is_empty() && counter.bytes().all(|b| b.is_ascii_digit()))
        .map(|(version, _)| version)
        .ok_or_else(|| {
            OrchestratorError::VersionFormat(format!("invalid xoa-hl RPM tag: {}", rpm_tag))
        })?;
    let (upstream, commit) = version.split_once('_').ok_or_else(|| {
        OrchestratorError::VersionFormat(format!("missing XO pin in RPM tag: {}", rpm_tag))
    })?;
    if !image_tag.starts_with("xoa-image-")
        || !safe(image_tag)
        || !safe(asset)
        || !safe(rpm)
        || !rpm.starts_with(&format!("xoa-hl-{}-", version))
        || !asset.ends_with(".xva") && !asset.ends_with(".xva.gz")
        || !safe(version)
        || !safe(upstream)
        || commit.len() != XO_SHORT_SHA_LEN
        || !commit.bytes().all(|b| b.is_ascii_hexdigit())
        || date.len() != 10
        || !date.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return Err(OrchestratorError::VersionFormat(
            "invalid XOA matrix entry".into(),
        ));
    }
    Ok(format!(
        "- image_tag: \"{image_tag}\"\n  build_date: \"{date}\"\n  asset: \"{asset}\"\n  xoa_hl_version: \"v{version}\"\n  rpm_tag: \"{rpm_tag}\"\n  rpm: \"{rpm}\"\n  upstream_xo: \"{upstream}\"\n  upstream_url: \"https://github.com/vatesfr/xen-orchestra/commit/{commit}\"\n"
    ))
}

async fn image_release_date(client: &GitHubClient, tag: &str) -> Option<String> {
    let url = format!(
        "https://api.github.com/repos/{}/build-xoa-hl/releases/tags/{}",
        OWNER, tag
    );
    let release = gh_json(client.get(&url), "XOA image release date")
        .await
        .ok()?;
    release["published_at"]
        .as_str()
        .and_then(|date| date.get(..10))
        .map(str::to_string)
}

/// Publication day (YYYY-MM-DD) of an xcp-ng-ce-iso release, if GitHub answers.
async fn iso_release_date(client: &GitHubClient, tag: &str) -> Option<String> {
    let url = format!(
        "https://api.github.com/repos/{}/xcp-ng-ce-iso/releases/tags/{}",
        OWNER, tag
    );
    let v = gh_json(client.get(&url), "iso release date").await.ok()?;
    v["published_at"]
        .as_str()
        .and_then(|d| d.get(..10))
        .map(str::to_string)
}

const CHANGELOG_REPOS: [&str; 6] = [
    "xcp-hl",
    "xoa-hl",
    "xolite-ce",
    "xoa-proxy",
    "xcp-ng-ce-iso",
    "build-xoa-hl",
];

/// Record release notes once the published release and its matrix row exist.
/// The release publication timestamps delimit the PR merge window, so the
/// publisher does not need a checkout or an appliance to produce the entry.
pub async fn append_changelog_entry(
    client: &GitHubClient,
    release_repo: &str,
    tag: &str,
    components: &[(&str, &str)],
) -> Result<(), OrchestratorError> {
    use base64::{engine::general_purpose, Engine as _};
    if !["xcp-ng-ce-iso", "build-xoa-hl"].contains(&release_repo)
        || tag.is_empty()
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || components.is_empty()
        || components
            .iter()
            .any(|(repo, version)| !CHANGELOG_REPOS.contains(repo) || version.is_empty())
    {
        return Err(OrchestratorError::InvalidArgument(
            "invalid changelog release identity".into(),
        ));
    }

    let url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}",
        OWNER, DOCS_REPO, CHANGELOG_DATA_PATH
    );
    let existing: GHFileContent = parse_github_response(
        client.get(&url).send().await.map_err(|e| {
            OrchestratorError::GitHubApi("read changelog data".into(), e.to_string())
        })?,
        "read changelog data",
    )
    .await?;
    let content = String::from_utf8(
        general_purpose::STANDARD
            .decode(
                existing
                    .content
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>(),
            )
            .map_err(|e| OrchestratorError::Base64Decode(e.to_string()))?,
    )?;
    let mut entries: Vec<serde_json::Value> = serde_json::from_str(&content)?;
    if entries
        .iter()
        .any(|entry| entry["repository"] == release_repo && entry["tag"] == tag)
    {
        tracing::info!("Changelog already records {}@{}", release_repo, tag);
        return Ok(());
    }

    let release_url = format!(
        "https://api.github.com/repos/{}/{}/releases/tags/{}",
        OWNER, release_repo, tag
    );
    let release = gh_json(client.get(release_url), "read published release").await?;
    if release["draft"] != false {
        return Err(OrchestratorError::VersionFormat(format!(
            "{}@{} is not published",
            release_repo, tag
        )));
    }
    let published = release["published_at"].as_str().ok_or_else(|| {
        OrchestratorError::VersionFormat(format!(
            "{}@{} has no publication time",
            release_repo, tag
        ))
    })?;
    let date = published.get(..10).ok_or_else(|| {
        OrchestratorError::VersionFormat(format!(
            "{}@{} has an invalid publication time",
            release_repo, tag
        ))
    })?;
    let previous = previous_release_time(client, release_repo, tag, published).await?;
    let changes = if let Some(start) = previous {
        merged_changelog_prs(client, &start, published).await?
    } else {
        Vec::new()
    };
    let entry = serde_json::json!({
        "repository": release_repo,
        "tag": tag,
        "date": date,
        "channel": if release["prerelease"] == true { "candidate" } else { "stable" },
        "components": components.iter().map(|(repository, version)| serde_json::json!({
            "repository": repository, "version": version
        })).collect::<Vec<_>>(),
        "changes": changes,
    });
    entries.insert(0, entry);
    let updated = format!("{}\n", serde_json::to_string_pretty(&entries)?);
    let message = format!("docs: record {} {} in changelog", release_repo, tag);
    let branch = format!("release-changelog/{}", tag);
    let pr = open_matrix_pr(client, &url, &branch, &message, &updated, &existing.sha).await?;
    let head_sha = pr["head"]["sha"].as_str().unwrap_or_default();
    let number = pr["number"].as_u64().unwrap_or_default();
    wait_for_check(
        client,
        DOCS_REPO,
        head_sha,
        "gitleaks",
        MATRIX_CHECK_TIMEOUT,
    )
    .await?;
    merge_pr(client, DOCS_REPO, number, &message).await?;
    let _ = client
        .delete(format!(
            "https://api.github.com/repos/{}/{}/git/refs/heads/{}",
            OWNER, DOCS_REPO, branch
        ))
        .send()
        .await;
    tracing::info!(
        "Changelog updated with {}@{} via #{}",
        release_repo,
        tag,
        number
    );
    Ok(())
}

async fn previous_release_time(
    client: &GitHubClient,
    repo: &str,
    tag: &str,
    published: &str,
) -> Result<Option<String>, OrchestratorError> {
    let mut previous: Option<String> = None;
    // Fetch enough pages for older releases, including delayed backfills.
    for page in 1..=10 {
        let url = format!("https://api.github.com/repos/{}/{}/releases", OWNER, repo);
        let releases = gh_json(
            client
                .get(&url)
                .query(&[("per_page", "100"), ("page", &page.to_string())]),
            "list releases for changelog",
        )
        .await?;
        let releases = releases
            .as_array()
            .ok_or_else(|| OrchestratorError::VersionFormat("invalid releases response".into()))?;
        for item in releases {
            if item["draft"] == true || item["tag_name"] == tag {
                continue;
            }
            if let Some(time) = item["published_at"].as_str() {
                if time < published && previous.as_deref().is_none_or(|old| time > old) {
                    previous = Some(time.to_string());
                }
            }
        }
        if releases.len() < 100 {
            return Ok(previous);
        }
    }
    Err(OrchestratorError::VersionFormat(
        "release history exceeds changelog pagination limit".into(),
    ))
}

fn changelog_changes(repo: &str, items: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut changes = Vec::new();
    for item in items {
        if item["labels"].as_array().is_some_and(|labels| {
            labels.iter().any(|label| {
                label["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("skip-changelog"))
            })
        }) {
            continue;
        }
        let (Some(title), Some(url)) = (item["title"].as_str(), item["html_url"].as_str()) else {
            continue;
        };
        let prefix = format!("https://github.com/{}/{}/pull/", OWNER, repo);
        if !title.trim().is_empty()
            && url.strip_prefix(&prefix).is_some_and(|number| {
                !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && !number.starts_with('0')
            })
        {
            changes.push(serde_json::json!({"repository": repo, "title": title, "url": url}));
        }
    }
    changes
}

async fn merged_changelog_prs(
    client: &GitHubClient,
    start: &str,
    end: &str,
) -> Result<Vec<serde_json::Value>, OrchestratorError> {
    let mut changes = Vec::new();
    for repo in CHANGELOG_REPOS {
        let query = format!(
            "repo:{}/{} is:pr is:merged merged:>{} merged:<={}",
            OWNER, repo, start, end
        );
        for page in 1..=10 {
            let search = gh_json(
                client.get("https://api.github.com/search/issues").query(&[
                    ("q", query.as_str()),
                    ("per_page", "100"),
                    ("page", &page.to_string()),
                ]),
                "search merged changelog PRs",
            )
            .await?;
            if search["incomplete_results"] == true {
                return Err(OrchestratorError::VersionFormat(format!(
                    "incomplete merged PR search for {}",
                    repo
                )));
            }
            if search["total_count"].as_u64().unwrap_or(1001) > 1000 {
                return Err(OrchestratorError::VersionFormat(format!(
                    "too many merged PRs for {}",
                    repo
                )));
            }
            let items = search["items"].as_array().ok_or_else(|| {
                OrchestratorError::VersionFormat("invalid PR search response".into())
            })?;
            changes.extend(changelog_changes(repo, items));
            if items.len() < 100 {
                break;
            }
        }
    }
    changes.sort_by(|a, b| a["url"].as_str().cmp(&b["url"].as_str()));
    changes.dedup_by(|a, b| a["url"] == b["url"]);
    Ok(changes)
}

#[cfg(test)]
mod changelog_tests {
    use super::*;

    #[test]
    fn filters_housekeeping_and_mismatched_pr_links() {
        let items = vec![
            serde_json::json!({"title":"A fix", "html_url":"https://github.com/Vagrantin/xoa-hl/pull/12", "labels":[]}),
            serde_json::json!({"title":"CI", "html_url":"https://github.com/Vagrantin/xoa-hl/pull/13", "labels":[{"name":"skip-changelog"}]}),
            serde_json::json!({"title":"Other", "html_url":"https://github.com/Vagrantin/xcp-hl/pull/14", "labels":[]}),
        ];
        let changes = changelog_changes("xoa-hl", &items);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["title"], "A fix");
    }
}

/// How long the matrix PR may wait for its required check.
const MATRIX_CHECK_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// Does the matrix already record this ISO tag? Makes the PR path idempotent.
pub fn matrix_has_entry(yaml: &str, iso_tag: &str) -> bool {
    let needle = format!("iso_version: \"{}\"", iso_tag);
    yaml.lines()
        .any(|l| l.trim_start().trim_start_matches("- ") == needle)
}

async fn gh_json(
    req: reqwest::RequestBuilder,
    context: &str,
) -> Result<serde_json::Value, OrchestratorError> {
    let res = req
        .send()
        .await
        .map_err(|e| OrchestratorError::GitHubApi(context.to_string(), e.to_string()))?;
    parse_github_response(res, context).await
}

/// Puts the new file on a fresh branch from main and opens (or reuses) its PR. Returns the PR JSON.
async fn open_matrix_pr(
    client: &GitHubClient,
    contents_url: &str,
    branch: &str,
    message: &str,
    yaml: &str,
    file_sha: &str,
) -> Result<serde_json::Value, OrchestratorError> {
    use base64::{engine::general_purpose, Engine as _};
    let api = format!("https://api.github.com/repos/{}/{}", OWNER, DOCS_REPO);

    let pulls = gh_json(
        client.get(format!("{}/pulls", api)).query(&[
            ("head", format!("{}:{}", OWNER, branch)),
            ("state", "open".to_string()),
        ]),
        "list matrix PRs",
    )
    .await?;
    if let Some(pr) = pulls.as_array().and_then(|a| a.first()) {
        tracing::info!("Reusing the open matrix PR #{}", pr["number"]);
        return Ok(pr.clone());
    }

    let main = gh_json(
        client.get(format!("{}/git/ref/heads/{}", api, DEFAULT_BRANCH)),
        "read main ref",
    )
    .await?;
    let main_sha = main["object"]["sha"].as_str().unwrap_or_default();
    // A leftover branch from an earlier failed run is the agent's own; start it again from main.
    let _ = client
        .delete(format!("{}/git/refs/heads/{}", api, branch))
        .send()
        .await;
    gh_json(
        client
            .post(format!("{}/git/refs", api))
            .json(&serde_json::json!({
                "ref": format!("refs/heads/{}", branch),
                "sha": main_sha,
            })),
        "create matrix branch",
    )
    .await?;
    gh_json(
        client.put(contents_url).json(&serde_json::json!({
            "message": message,
            "content": general_purpose::STANDARD.encode(yaml.as_bytes()),
            "sha": file_sha,
            "branch": branch,
        })),
        "commit matrix entry",
    )
    .await?;
    gh_json(
        client.post(format!("{}/pulls", api)).json(&serde_json::json!({
            "title": message,
            "head": branch,
            "base": DEFAULT_BRANCH,
            "body": "Opened by a release agent after successful publication; merged once the required checks pass.",
        })),
        "open matrix PR",
    )
    .await
}

/// Waits for check run `name` on `sha` to complete; any conclusion but success is an error.
pub async fn wait_for_check(
    client: &GitHubClient,
    repo: &str,
    sha: &str,
    name: &str,
    timeout: Duration,
) -> Result<(), OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/commits/{}/check-runs?check_name={}",
        OWNER, repo, sha, name
    );
    let deadline = Instant::now() + timeout;
    loop {
        // A transient API error is retried like a pending check, until the deadline.
        if let Ok(runs) = gh_json(client.get(&url), "check runs").await {
            let runs = runs["check_runs"].as_array().cloned().unwrap_or_default();
            if runs.iter().any(|r| r["conclusion"] == "success") {
                return Ok(());
            }
            let done: Vec<_> = runs.iter().filter(|r| r["status"] == "completed").collect();
            if !runs.is_empty() && done.len() == runs.len() {
                return Err(OrchestratorError::GitHubApi(
                    format!("{}@{}", repo, &sha[..7.min(sha.len())]),
                    format!(
                        "required check {} concluded {}",
                        name, done[0]["conclusion"]
                    ),
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(OrchestratorError::Timeout(format!(
                "check {} on {}@{}",
                name, repo, sha
            )));
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

/// Merges a PR whose checks passed. Retries briefly: GitHub may not see the check as satisfied yet.
pub async fn merge_pr(
    client: &GitHubClient,
    repo: &str,
    number: u64,
    title: &str,
) -> Result<(), OrchestratorError> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/pulls/{}/merge",
        OWNER, repo, number
    );
    let mut last = None;
    for _ in 0..6 {
        match gh_json(
            client
                .put(&url)
                .json(&serde_json::json!({ "merge_method": "squash", "commit_title": title })),
            &format!("merge {}#{}", repo, number),
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    Err(last.expect("at least one attempt"))
}
