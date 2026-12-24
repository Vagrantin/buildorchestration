//! XOA VM Agent - Replaces setup-xoa-builder.sh
//!
//! Builds XOA-HL (Xen Orchestra Appliance - Home Lab Edition) XVA images.
//!
//! Workflow:
//!  1. Check if rebuild needed (xoa-hl/build-xoa-hl HEAD SHAs vs image_xoa_hl_sha/image_build_xoa_hl_sha)
//!  2. Push the xoa-hl `v{version}-ce{N}` tag and wait for its RPM release
//!  3. Validate prerequisites (Packer, plugin, disk, ports)
//!  4. Sync repository
//!  5. Resolve dynamic values (ISO checksum, RPM URL, credentials)
//!  6. Generate temporary build files (inst.ks, almalinux-build.json)
//!  7. Run packer validate + build
//!  8. Locate generated XVA
//!  9. Create GitHub Release on build-xoa-hl and upload XVA
//! 10. Persist version state
//! 11. Write final status

use anyhow::{bail, Context, Result};

use chrono::{DateTime, Utc};
use shared::{
    append_changelog_entry, append_xoa_release_matrix_entry, create_and_push_tag,
    create_github_client, fetch_release_by_tag, fetch_releases, fetch_repo_head_sha,
    fetch_tag_commit_sha, fetch_xoa_hl_upstream_pin, list_active_runs, load_credential,
    load_github_token, locate_tag_triggered_run, only_non_build_changes, parse_ce_tag,
    query_run_conclusion, AgentStatus, ComponentVersionState, GitHubClient, ReleaseInfo,
    WorkflowStatus,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::fs as async_fs;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command as AsyncCommand;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

// ── Constants ────────────────────────────────────────────────────────────────

const STATUS_FILE: &str = "/var/lib/xcp-hl-orchestrator/xoa-vm-agent.status.json";
/// Infrastructure config (non-secret), format of xoa-vm-agent/build.config.sample.
/// Missing file = baked-in defaults.
const BUILD_CONFIG_FILE: &str = "/etc/xcp-orchestrator/build.config";
/// Overrides BUILD_CONFIG_FILE; Jenkins renders its own config per run.
const BUILD_CONFIG_ENV: &str = "XOA_BUILD_CONFIG";
const VERSION_STATE_FILE: &str = "/var/lib/xcp-hl-orchestrator/xoa_agent_version_state.json";
const REPO_DIR: &str = "/var/lib/xcp-hl-orchestrator/repos/build-xoa-hl";
const BUILD_DIR: &str = "/var/lib/xcp-hl-orchestrator/build/xoa-hl";
const OUTPUT_DIR: &str = "/var/lib/xcp-hl-orchestrator/output/xoa-hl";

/// Full "owner/repo" path, used directly in API URLs that do not go through
/// the shared helpers (which prepend OWNER themselves).
///
/// `xoa-hl` holds the source and its RPM releases; the VM images this agent
/// builds are published on `build-xoa-hl`, the repo they are built from
/// (Vagrantin/xcp-hl#22). Image releases published before that move stay on
/// `xoa-hl` so already-shipped ISOs keep resolving them.
const BUILD_XOA_HL_REPO: &str = "Vagrantin/build-xoa-hl";

/// Full "owner/repo" path of the source repo publishing the RPM releases.
const XOA_HL_REPO: &str = "Vagrantin/xoa-hl";

/// Tag prefix distinguishing this agent's VM-image releases (xoa-image-{date}-{sha7})
/// from the RPM releases created by the workflow (v{version}-ce{N}).
const IMAGE_TAG_PREFIX: &str = "xoa-image-";

const ALMALINUX_VERSION: &str = "9";
const ALMALINUX_ISO_URL: &str =
    "https://repo.almalinux.org/almalinux/9/isos/x86_64/AlmaLinux-9-latest-x86_64-minimal.iso";

/// Built-in ISO SR of every XCP-HL host; SR_ISO_NAME overrides.
const DEFAULT_ISO_SR_NAME: &str = "XCP-HL ISO library";
/// Directory behind the built-in ISO library, named in the "SR full" message.
const ISO_LIBRARY_DIR: &str = "/var/opt/xen/xcp-hl-iso";

/// Default minimum free space (GB) for build + output artefacts; MIN_FREE_DISK_GB overrides.
const DEFAULT_MIN_FREE_DISK_GB: u64 = 100;

/// Ports Packer's embedded HTTP server may bind to (kickstart delivery).
/// All must be free at build time.
const REQUIRED_PORTS: &[u16] = &[
    8000, 8001, 8002, 8003, 8004, 8005, 8006, 8007, 8008, 8009, 9000,
];

/// Hard timeout for the full Packer build.
const PACKER_TIMEOUT: Duration = Duration::from_secs(3600);

/// Grace period between SIGTERM and SIGKILL when Packer times out.
const PACKER_SIGTERM_GRACE: Duration = Duration::from_secs(30);

/// Packer builds tried when the VNC console was not ready yet; other failures are not retried.
const PACKER_ATTEMPTS: u32 = 2;

/// Packer's line when it reached the VM console before the VNC server was up.
const PACKER_VNC_RACE: &str = "Error establishing VNC session";

/// A Packer build lost the race to the VM's VNC console: retried once its VM is removed.
#[derive(Debug)]
struct PackerVncRace {
    vm: Option<String>,
}

impl std::fmt::Display for PackerVncRace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Packer build failed: VNC console not ready ({})",
            PACKER_VNC_RACE
        )
    }
}

impl std::error::Error for PackerVncRace {}

/// Hard timeout waiting for the xoa-hl GA workflow to complete.
const WORKFLOW_TIMEOUT: Duration = Duration::from_secs(3600);

/// Hard timeout waiting for the release carrying the pushed tag to appear with
/// its RPM asset. The workflow is already reported successful at that point,
/// so this only covers the lag between the release call and the API listing it.
const RPM_RELEASE_TIMEOUT: Duration = Duration::from_secs(900); // 15 minutes

/// Gap between two release-availability polls.
const RPM_RELEASE_POLL_INTERVAL: Duration = Duration::from_secs(20);

/// Gap between two polls for running xoa-hl workflows.
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Releases read from xoa-hl when backfilling the ce counter. The list is
/// polluted with legacy tags, so it has to be long enough to reach a ce one.
const XOA_HL_RELEASE_SCAN: u8 = 30;

// ── Version State ─────────────────────────────────────────────────────────────

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
struct XoaHlVersionState {
    /// xoa-hl HEAD SHA the last successfully built XVA image came from.
    /// The alias reads state files written before the fields were renamed.
    #[serde(default, alias = "last_built_sha")]
    pub image_xoa_hl_sha: String,
    /// build-xoa-hl HEAD SHA the last successfully built XVA image came from.
    #[serde(default, alias = "last_built_sha_build_xoa_hl")]
    pub image_build_xoa_hl_sha: String,
    /// Tag of the last published XVA image release.
    #[serde(default, alias = "last_tag")]
    pub image_tag: String,
    /// Exact RPM consumed by that image, independent of later RPM build attempts.
    #[serde(default)]
    pub image_rpm_tag: String,
    #[serde(default, alias = "last_built_at")]
    pub image_built_at: Option<DateTime<Utc>>,
    /// RPM release state: upstream version, ce counter, last `v{version}-ce{N}`
    /// tag and the xoa-hl SHA it was cut from. Absent in pre-ce state files.
    #[serde(default)]
    pub rpm: ComponentVersionState,
}

impl XoaHlVersionState {
    fn load() -> Result<Self> {
        if Path::new(VERSION_STATE_FILE).exists() {
            let content = std::fs::read_to_string(VERSION_STATE_FILE)
                .context("Failed to read XOA-HL version state")?;
            Ok(serde_json::from_str(&content).unwrap_or_default())
        } else {
            Ok(Self::default())
        }
    }

    fn save(&self) -> Result<()> {
        let path = Path::new(VERSION_STATE_FILE);
        std::fs::create_dir_all(path.parent().unwrap())
            .context("Failed to create state directory")?;
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, serde_json::to_string_pretty(self)?)
            .context("Failed to write version state temp file")?;
        std::fs::rename(&temp, path).context("Failed to rename version state file")?;
        debug!("XOA-HL version state saved");
        Ok(())
    }
}

// ── Build Config ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct BuildConfig {
    xcpng_ip: String,
    xcpng_user: String,
    xcpng_password: String,
    sr_name: String,
    /// SR the ISO is uploaded to when it exists on the host; empty means sr_name.
    sr_iso_name: String,
    /// Upload SR chosen on the host before Packer runs: sr_iso_name or, when absent, sr_name.
    iso_upload_sr: String,
    vm_network_name: String,
    vm_name: String,
    vm_disk_size_mb: u32,
    vm_memory_mb: u32,
    almalinux_root_password: String,
    almalinux_iso_url: String,
    almalinux_iso_checksum: String,
    /// The checksum-named ISO disk is already on the build host: Packer attaches it, no upload.
    reuse_iso_vdi: bool,
    xoa_hl_rpm_url: String,
    /// xoa-hl release tag the RPM comes from, written into /etc/xoa-hl-vm-release.
    xoa_hl_tag: String,
    xe_guest_utilities_url: String,
    xe_guest_utilities_xenstore_url: String,
    min_free_disk_gb: u64,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            xcpng_ip: "192.168.1.10".to_string(),
            xcpng_user: "root".to_string(),
            xcpng_password: String::new(),
            sr_name: "Local storage".to_string(),
            sr_iso_name: DEFAULT_ISO_SR_NAME.to_string(),
            iso_upload_sr: String::new(),
            vm_network_name: "Pool-wide network associated with eth0".to_string(),
            vm_name: "XOA-hl".to_string(),
            vm_disk_size_mb: 10000,
            vm_memory_mb: 2048,
            almalinux_root_password: String::new(),
            almalinux_iso_url: ALMALINUX_ISO_URL.to_string(),
            almalinux_iso_checksum: String::new(),
            reuse_iso_vdi: false,
            xoa_hl_rpm_url: String::new(),
            xoa_hl_tag: String::new(),
            xe_guest_utilities_url:
                "https://github.com/xenserver/xe-guest-utilities/releases/download/v10.0.0/xe-guest-utilities-10.0.0-1.x86_64.rpm"
                    .to_string(),
            xe_guest_utilities_xenstore_url:
                "https://github.com/xenserver/xe-guest-utilities/releases/download/v10.0.0/xe-guest-utilities-xenstore-10.0.0-1.x86_64.rpm"
                    .to_string(),
            min_free_disk_gb: DEFAULT_MIN_FREE_DISK_GB,
        }
    }
}

impl BuildConfig {
    /// Defaults overlaid with /etc/xcp-orchestrator/build.config when present.
    /// A missing file is non-fatal (baked-in defaults keep working); a file
    /// that exists but fails to parse is fatal, a half-applied config
    /// pointing at the wrong host is worse than stopping.
    fn load() -> Result<Self> {
        let path = std::env::var(BUILD_CONFIG_ENV)
            .ok()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| BUILD_CONFIG_FILE.to_string());
        Self::load_from(&path)
    }

    fn load_from(path: &str) -> Result<Self> {
        let mut config = Self::default();
        match std::fs::read_to_string(path) {
            Ok(content) => {
                apply_build_config(&mut config, &content)
                    .with_context(|| format!("Failed to parse {}", path))?;
                info!(
                    "Build config loaded from {}: xcpng_ip={}, xcpng_user={}, sr_name={:?}, \
                     sr_iso_name={:?}, network={:?}, vm_name={}, disk={}MB, memory={}MB, \
                     min_free={}GB",
                    path,
                    config.xcpng_ip,
                    config.xcpng_user,
                    config.sr_name,
                    config.sr_iso_name,
                    config.vm_network_name,
                    config.vm_name,
                    config.vm_disk_size_mb,
                    config.vm_memory_mb,
                    config.min_free_disk_gb,
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!(
                    "No {} found, using baked-in default build config. \
                     Set XOA_BUILD_CONFIG or install one from build.config.sample.",
                    path
                );
            }
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to read {}", path));
            }
        }
        Ok(config)
    }
}

/// Overlay shell-style KEY="VALUE" lines onto a BuildConfig. Blank lines and
/// `#` comments are skipped, surrounding quotes are stripped (the file stays
/// `source`-able from a shell). Unknown keys warn but don't fail; secrets are
/// deliberately not accepted here (LoadCredential only).
fn apply_build_config(config: &mut BuildConfig, content: &str) -> Result<()> {
    for (lineno, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("line {}: expected KEY=VALUE, got {:?}", lineno + 1, raw))?;
        let key = key.trim();
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);

        let parse_mb = |v: &str| {
            v.parse::<u32>().with_context(|| {
                format!("line {}: {} must be a number, got {:?}", lineno + 1, key, v)
            })
        };
        let parse_gb = |v: &str| {
            v.parse::<u64>().with_context(|| {
                format!("line {}: {} must be a number, got {:?}", lineno + 1, key, v)
            })
        };

        match key {
            "XCPNG_IP" => config.xcpng_ip = value.to_string(),
            "XCPNG_USER" => config.xcpng_user = value.to_string(),
            "SR_NAME" => config.sr_name = value.to_string(),
            "SR_ISO_NAME" => config.sr_iso_name = value.to_string(),
            "VM_NETWORK_NAME" => config.vm_network_name = value.to_string(),
            "VM_NAME" => config.vm_name = value.to_string(),
            "VM_DISK_SIZE_MB" => config.vm_disk_size_mb = parse_mb(value)?,
            "VM_MEMORY_MB" => config.vm_memory_mb = parse_mb(value)?,
            "MIN_FREE_DISK_GB" => config.min_free_disk_gb = parse_gb(value)?,
            "ALMALINUX_ISO_URL" => config.almalinux_iso_url = value.to_string(),
            "XE_GUEST_UTILITIES_URL" => config.xe_guest_utilities_url = value.to_string(),
            "XE_GUEST_UTILITIES_XENSTORE_URL" => {
                config.xe_guest_utilities_xenstore_url = value.to_string()
            }
            _ => warn!(
                "build.config line {}: unknown key {:?} ignored",
                lineno + 1,
                key
            ),
        }
    }
    Ok(())
}

// ── xoa-hl RPM release model ──────────────────────────────────────────────────

/// What xoa-hl needs before the image can be built, decided before any push.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RpmBump {
    /// A published release already covers HEAD; build the image against `tag`.
    NoChange { tag: String },
    /// Push `v{version}-ce{counter}` and let CI build and publish the RPM.
    Bump { version: String, counter: u32 },
}

/// Web page of an xoa-hl release, for the status file entries.
fn release_url_for(tag: &str) -> String {
    format!("https://github.com/{}/releases/tag/{}", XOA_HL_REPO, tag)
}

/// The RPM download URL carried by a release, if any. A ce release carries
/// exactly one asset, the RPM.
fn rpm_asset_url(release: &ReleaseInfo) -> Option<String> {
    release
        .assets
        .iter()
        .find(|a| a.name.ends_with(".rpm"))
        .map(|a| a.browser_download_url.clone())
}

/// Highest-numbered xoa-hl ce release of `expected_version`, as
/// `(release, counter)`.
///
/// xoa-hl's release list also carries legacy `xoa-image-*` tags and the bare
/// `v{version}` tag from before the ce model, so the filter is strict: the tag
/// must parse as `v{version}-ce{N}` *and* its version half must match.
fn newest_ce_release<'a>(
    releases: &'a [ReleaseInfo],
    expected_version: &str,
) -> Option<(&'a ReleaseInfo, u32)> {
    releases
        .iter()
        .filter_map(|r| match parse_ce_tag(&r.tag_name) {
            Some((version, counter)) if version == expected_version => Some((r, counter)),
            _ => None,
        })
        .max_by_key(|(_, counter)| *counter)
}

/// Counter of the next ce tag: 1 for a version never released before,
/// otherwise one past the highest counter known. `released_counter` comes from
/// the published releases and covers lost or stale local state.
fn next_ce_counter(
    state: &ComponentVersionState,
    version: &str,
    released_counter: Option<u32>,
) -> u32 {
    let local = if state.upstream_version == version {
        state.ce_counter
    } else {
        0
    };
    local.max(released_counter.unwrap_or(0)) + 1
}

/// Decide whether xoa-hl needs a new RPM release for `head_sha`.
///
/// The version comes from the `UPSTREAM_XO` pin, not from the tags: nothing
/// moves until that file or the repo HEAD does. When the local state is empty
/// or stale, the published releases are the ground truth and `state` is
/// backfilled from them.
async fn decide_rpm_bump(
    client: &GitHubClient,
    state: &mut ComponentVersionState,
    head_sha: &str,
) -> Result<RpmBump> {
    let pin = fetch_xoa_hl_upstream_pin(client)
        .await
        .context("Failed to read the xoa-hl UPSTREAM_XO pin")?;
    let version = pin.version_string();
    info!(
        "xoa-hl: upstream pin {} resolves to version {}",
        pin.xo_version, version
    );

    if version == state.upstream_version
        && !state.last_tag.is_empty()
        && (head_sha == state.last_built_sha
            || only_non_build_changes(client, "xoa-hl", &state.last_built_sha, head_sha).await)
    {
        return Ok(RpmBump::NoChange {
            tag: state.last_tag.clone(),
        });
    }

    let releases = match fetch_releases(client, "xoa-hl", XOA_HL_RELEASE_SCAN).await {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "Could not list xoa-hl releases ({}); trusting local state.",
                e
            );
            Vec::new()
        }
    };
    let newest = newest_ce_release(&releases, &version);

    if let Some((release, counter)) = newest {
        let tag = release.tag_name.clone();
        if rpm_asset_url(release).is_none() {
            warn!(
                "xoa-hl release {} carries no RPM asset, a new release is needed.",
                tag
            );
        } else {
            match fetch_tag_commit_sha(client, "xoa-hl", &tag).await {
                Ok(sha) if sha == head_sha => {
                    info!(
                        "xoa-hl: release {} already matches HEAD, backfilling state.",
                        tag
                    );
                    state.upstream_version = version;
                    state.ce_counter = counter;
                    state.last_tag = tag.clone();
                    state.last_built_sha = head_sha.to_string();
                    return Ok(RpmBump::NoChange { tag });
                }
                Ok(_) => {}
                Err(e) => warn!("Could not resolve xoa-hl tag {} ({}); rebuilding.", tag, e),
            }
        }
    }

    let counter = next_ce_counter(state, &version, newest.map(|(_, c)| c));
    Ok(RpmBump::Bump { version, counter })
}

// ── Main Workflow ─────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("xoa_vm_agent=info,shared=info,warn")
        .init();

    info!("Starting XOA VM Agent...");

    let mut force = false;
    let mut record_matrix = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--force" => force = true,
            "--record-matrix" => record_matrix = true,
            other => bail!(
                "Invalid argument: {} (usage: xoa-vm-agent [--force | --record-matrix])",
                other
            ),
        }
    }
    if force && record_matrix {
        bail!("--force and --record-matrix cannot be combined");
    }
    if force {
        info!("FORCE MODE: image-build skip rules will be bypassed.");
    }

    let mut status = AgentStatus::new("initialization", WorkflowStatus::InProgress);
    status.write_to_file(STATUS_FILE)?;

    // Load the build config first: a bad config must fail before any tag is pushed.
    let mut config = match BuildConfig::load() {
        Ok(c) => c,
        Err(e) => {
            status.status = WorkflowStatus::Failure;
            status.detail = format!("Build config invalid: {}", e);
            status.write_to_file(STATUS_FILE)?;
            return Err(e);
        }
    };

    let mut version_state = XoaHlVersionState::load()?;
    let token = load_github_token().context("Failed to load GitHub token")?;
    let client = create_github_client(&token)?;

    if record_matrix {
        if version_state.image_tag.is_empty() {
            bail!("--record-matrix needs a saved image");
        }
        if !record_image_matrix(
            &client,
            &version_state.image_tag,
            &version_state.image_rpm_tag,
        )
        .await?
        {
            bail!("saved image has no recorded RPM provenance; do not infer it from current RPM state");
        }
        status.status = WorkflowStatus::Success;
        status.detail = format!(
            "Recorded image {} in release matrix",
            version_state.image_tag
        );
        status.write_to_file(STATUS_FILE)?;
        return Ok(());
    }

    // ── PHASE 1: Determine if rebuild is needed ──────────────────────────────
    info!("PHASE 1: Checking if rebuild is needed...");
    status.phase = "phase_1_check_rebuild".to_string();
    status.write_to_file(STATUS_FILE)?;

    let repo_head_sha = fetch_repo_head_sha(&client, "xoa-hl")
        .await
        .context("Failed to fetch xoa-hl HEAD SHA")?;
    // build-xoa-hl carries the Packer/kickstart/first-boot scripts this agent
    // builds with, a change there must trigger a rebuild too (Vagrantin/xcp-hl#47).
    let build_xoa_hl_head_sha = fetch_repo_head_sha(&client, "build-xoa-hl")
        .await
        .context("Failed to fetch build-xoa-hl HEAD SHA")?;

    // A skip requires a *published image* for HEAD of both repos, not just
    // unchanged xoa-hl code: the workflow's RPM release and this agent's XVA
    // image release are separate artefacts, and the image is the one this
    // agent exists to ship.
    // Commits touching only non-build files (AGENTS.md, docs/...) do not call for a new image.
    let xoa_hl_unchanged = repo_head_sha == version_state.image_xoa_hl_sha
        || only_non_build_changes(
            &client,
            "xoa-hl",
            &version_state.image_xoa_hl_sha,
            &repo_head_sha,
        )
        .await;
    let build_xoa_hl_unchanged = build_xoa_hl_head_sha == version_state.image_build_xoa_hl_sha
        || only_non_build_changes(
            &client,
            "build-xoa-hl",
            &version_state.image_build_xoa_hl_sha,
            &build_xoa_hl_head_sha,
        )
        .await;
    if !force
        && !version_state.image_xoa_hl_sha.is_empty()
        && xoa_hl_unchanged
        && build_xoa_hl_unchanged
        && version_state.image_tag.starts_with(IMAGE_TAG_PREFIX)
    {
        info!(
            "No changes since image {} was built (xoa-hl: {}, build-xoa-hl: {}), skipping.",
            version_state.image_tag,
            &repo_head_sha[..7],
            &build_xoa_hl_head_sha[..7]
        );
        record_image_matrix(
            &client,
            &version_state.image_tag,
            &version_state.image_rpm_tag,
        )
        .await?;
        status.status = WorkflowStatus::Skipped;
        status.detail = format!("No changes (SHA: {})", &repo_head_sha[..7]);
        status.write_to_file(STATUS_FILE)?;
        return Ok(());
    }

    // Local state is empty or untrustworthy, check the published images
    // (ground truth). An xoa-image-* release with an XVA asset for HEAD means
    // everything is done. Images live on build-xoa-hl, RPM releases on xoa-hl,
    // which Phase 2 handles on its own.
    let short_sha = repo_head_sha[..7.min(repo_head_sha.len())].to_string();

    match fetch_releases(&client, "build-xoa-hl", 30).await {
        Ok(releases) => {
            if let Some(image) = releases
                .iter()
                .find(|r| is_image_release_for(r, &short_sha, &build_xoa_hl_head_sha))
            {
                if force {
                    info!(
                        "Image {} already published for HEAD (SHA: {}) but --force given, rebuilding.",
                        image.tag_name, short_sha
                    );
                } else {
                    info!(
                        "Image {} already published for HEAD (SHA: {}), skipping.",
                        image.tag_name, short_sha
                    );
                    // A discovered image must identify its own RPM. Mutable RPM state
                    // can belong to a later failed build and is not image provenance.
                    record_image_matrix(&client, &image.tag_name, "").await?;
                    version_state.image_rpm_tag =
                        parse_image_rpm_tag(&image.body)?.unwrap_or_default();
                    version_state.image_xoa_hl_sha = repo_head_sha.clone();
                    version_state.image_build_xoa_hl_sha = build_xoa_hl_head_sha.clone();
                    version_state.image_tag = image.tag_name.clone();
                    version_state.image_built_at = Some(Utc::now());
                    version_state.save()?;
                    status.status = WorkflowStatus::Skipped;
                    status.detail = format!(
                        "Image {} already published (SHA: {})",
                        image.tag_name, short_sha
                    );
                    status.set_component("xoa-hl", WorkflowStatus::Skipped, String::new());
                    status.set_component(
                        "xoa-image",
                        WorkflowStatus::Success,
                        image.html_url.clone(),
                    );
                    status.write_to_file(STATUS_FILE)?;
                    return Ok(());
                }
            }
        }
        Err(e) => warn!(
            "Could not list build-xoa-hl releases ({}); proceeding with full build.",
            e
        ),
    }

    // Before any tag: run #93 published an RPM, then had no room for its image.
    if let Err(e) = check_disk_space(config.min_free_disk_gb).await {
        error!("Not starting the build: {:#}", e);
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Not started, no RPM tag pushed: {:#}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 2: Ensure an RPM release exists for HEAD ────────────────────────
    info!("PHASE 2: Resolving the xoa-hl RPM release...");
    status.phase = "phase_2_rpm_release".to_string();
    status.write_to_file(STATUS_FILE)?;

    // Never decide while an xoa-hl build is running: its release is not
    // listed yet, and a second tag would start a duplicate build.
    status.detail = "Waiting for running xoa-hl workflows".to_string();
    status.write_to_file(STATUS_FILE)?;
    if let Err(e) = wait_for_xoa_hl_idle(&client, WORKFLOW_TIMEOUT).await {
        error!("xoa-hl never went idle: {:#}", e);
        status.status = WorkflowStatus::Failure;
        status.detail = format!("xoa-hl workflows still running: {:#}", e);
        status.set_component("xoa-hl", WorkflowStatus::Failure, String::new());
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // Commit the image is built from: HEAD, or the fallback RPM's commit.
    let mut image_source_sha = repo_head_sha.clone();

    // decide_rpm_bump may backfill the ce counter from the published releases,
    // so it works on a clone that is merged back whatever it decides.
    let mut rpm_state = version_state.rpm.clone();
    let decision = decide_rpm_bump(&client, &mut rpm_state, &repo_head_sha).await;
    version_state.rpm = rpm_state;

    let decision = match decision {
        Ok(d) => d,
        Err(e) => {
            error!("xoa-hl RPM bump detection failed: {}", e);
            status.status = WorkflowStatus::Failure;
            status.detail = format!("RPM bump detection failed: {}", e);
            status.set_component("xoa-hl", WorkflowStatus::Failure, String::new());
            status.write_to_file(STATUS_FILE)?;
            return Err(e);
        }
    };

    let rpm_tag = match decision {
        RpmBump::NoChange { tag } => {
            info!(
                "xoa-hl: release {} already covers HEAD (SHA: {}), skipping the RPM build.",
                tag, short_sha
            );
            status.set_component("xoa-hl", WorkflowStatus::Skipped, release_url_for(&tag));
            tag
        }
        RpmBump::Bump { version, counter } => {
            let base_tag = format!("v{}-ce{}", version, counter);
            info!(
                "xoa-hl: pushing tag {} on HEAD to trigger the RPM build.",
                base_tag
            );
            status.detail = format!("Pushing xoa-hl tag {}", base_tag);
            status.write_to_file(STATUS_FILE)?;

            let trigger_time = Utc::now();
            let actual_tag =
                match create_and_push_tag(&client, "xoa-hl", &base_tag, &repo_head_sha).await {
                    Ok(t) => t,
                    Err(e) => {
                        error!("xoa-hl tag push failed: {}", e);
                        status.status = WorkflowStatus::Failure;
                        status.detail = format!("Tag push failed: {}", e);
                        status.set_component("xoa-hl", WorkflowStatus::Failure, String::new());
                        status.write_to_file(STATUS_FILE)?;
                        return Err(e.into());
                    }
                };

            let (run_id, run_url) = match locate_tag_triggered_run(
                &client,
                "xoa-hl",
                "build-xoa.yml",
                &actual_tag,
                trigger_time,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    error!(
                        "Could not locate the run triggered by {}: {}",
                        actual_tag, e
                    );
                    status.status = WorkflowStatus::Failure;
                    status.detail = format!("Workflow run not found: {}", e);
                    status.set_component(
                        "xoa-hl",
                        WorkflowStatus::Failure,
                        release_url_for(&actual_tag),
                    );
                    status.write_to_file(STATUS_FILE)?;
                    return Err(e.into());
                }
            };

            status.url = run_url.clone();
            status.detail = format!("Waiting for workflow: {}", run_url);
            status.set_component("xoa-hl", WorkflowStatus::InProgress, run_url.clone());
            status.write_to_file(STATUS_FILE)?;

            let outcome = match wait_for_workflow(&client, run_id, &run_url, WORKFLOW_TIMEOUT).await
            {
                Ok(o) => o,
                Err(e) => {
                    error!("xoa-hl workflow failed: {}", e);
                    status.status = WorkflowStatus::Failure;
                    status.detail = format!("Workflow failed: {}", e);
                    status.set_component("xoa-hl", WorkflowStatus::Failure, run_url.clone());
                    status.write_to_file(STATUS_FILE)?;
                    return Err(e);
                }
            };

            if let WorkflowOutcome::Ended(conclusion) = outcome {
                let msg = format!("xoa-hl workflow ended with '{}' ({})", conclusion, run_url);
                if !may_fall_back_to_last_rpm(xoa_hl_unchanged) {
                    error!("{}", msg);
                    status.status = WorkflowStatus::Failure;
                    status.detail = format!("Workflow failed: {}", msg);
                    status.set_component("xoa-hl", WorkflowStatus::Failure, run_url.clone());
                    status.write_to_file(STATUS_FILE)?;
                    bail!(msg);
                }
                warn!(
                    "{}; xoa-hl is unchanged, falling back to the last published RPM.",
                    msg
                );
                match resolve_fallback_rpm(&client).await {
                    Ok((tag, sha)) => {
                        warn!(
                            "Building on RPM release {} (xoa-hl commit {}).",
                            tag,
                            &sha[..7.min(sha.len())]
                        );
                        status.set_component(
                            "xoa-hl",
                            WorkflowStatus::Skipped,
                            release_url_for(&tag),
                        );
                        image_source_sha = sha;
                        tag
                    }
                    Err(e) => {
                        error!("{}; no fallback RPM: {:#}", msg, e);
                        status.status = WorkflowStatus::Failure;
                        status.detail = format!("{}; no fallback RPM: {:#}", msg, e);
                        status.set_component("xoa-hl", WorkflowStatus::Failure, run_url.clone());
                        status.write_to_file(STATUS_FILE)?;
                        return Err(e);
                    }
                }
            } else {
                info!("xoa-hl workflow completed successfully");

                // The workflow publishes the release as its last step; the API can
                // still lag behind it, so wait for the asset itself.
                if let Err(e) =
                    wait_for_rpm_release(&client, &actual_tag, RPM_RELEASE_TIMEOUT).await
                {
                    error!("xoa-hl release {} never carried an RPM: {}", actual_tag, e);
                    status.status = WorkflowStatus::Failure;
                    status.detail = format!("RPM release unavailable: {}", e);
                    status.set_component("xoa-hl", WorkflowStatus::Failure, run_url.clone());
                    status.write_to_file(STATUS_FILE)?;
                    return Err(e);
                }
                status.set_component("xoa-hl", WorkflowStatus::Success, run_url.clone());

                // Persist as soon as the RPM exists: a later Packer failure must not
                // make the next run push yet another tag for the same commit.
                version_state.rpm.upstream_version = version;
                version_state.rpm.ce_counter =
                    parse_ce_tag(&actual_tag).map(|(_, c)| c).unwrap_or(counter);
                version_state.rpm.last_tag = actual_tag.clone();
                version_state.rpm.last_built_sha = repo_head_sha.clone();
                version_state
                    .save()
                    .context("Failed to persist xoa-hl RPM state")?;

                actual_tag
            }
        }
    };

    // ── PHASE 3: Validate prerequisites ──────────────────────────────────────
    // Includes the disk again: waiting for the RPM build can take hours.
    info!("PHASE 3: Validating prerequisites...");
    status.phase = "phase_3_validate_prerequisites".to_string();
    status.write_to_file(STATUS_FILE)?;

    if let Err(e) = validate_prerequisites(config.min_free_disk_gb).await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Prerequisite check failed: {}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 4: Sync repository ──────────────────────────────────────────────
    info!("PHASE 4: Synchronizing repository...");
    status.phase = "phase_4_sync_repo".to_string();
    status.write_to_file(STATUS_FILE)?;

    if let Err(e) = sync_repository().await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Repository sync failed: {}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 5: Resolve dynamic values ──────────────────────────────────────
    info!("PHASE 5: Resolving dynamic values...");
    status.phase = "phase_5_resolve_values".to_string();
    status.write_to_file(STATUS_FILE)?;

    if let Err(e) = resolve_dynamic_values(&client, &mut config, &rpm_tag).await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Value resolution failed: {}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }
    // Fatal: a missing ISO library falls back to SR_NAME, a full or unplugged one stops the build.
    if let Err(e) = prepare_iso_vdi(&mut config).await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("ISO SR check failed: {:#}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 6: Generate build files ────────────────────────────────────────
    info!("PHASE 6: Generating build files...");
    status.phase = "phase_6_generate_files".to_string();
    status.write_to_file(STATUS_FILE)?;

    let build_dir = PathBuf::from(BUILD_DIR);
    if let Err(e) = generate_build_files(&build_dir, &config).await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Build file generation failed: {}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 7: Run Packer ───────────────────────────────────────────────────
    info!(
        "PHASE 7: Running Packer (timeout: {} min)...",
        PACKER_TIMEOUT.as_secs() / 60
    );
    status.phase = "phase_7_run_packer".to_string();
    status.detail = "Running packer validate + build".to_string();
    status.write_to_file(STATUS_FILE)?;

    let mut attempt = 1;
    let build_vm = loop {
        let e = match run_packer(&build_dir).await {
            Ok(vm) => break vm,
            Err(e) => e,
        };
        if let Some(race) = e.downcast_ref::<PackerVncRace>() {
            if attempt < PACKER_ATTEMPTS {
                warn!(
                    "Packer attempt {}/{}: {}; retrying",
                    attempt, PACKER_ATTEMPTS, race
                );
                // The failed VM would stay next to the retry's: remove it, keep the cached ISO.
                if let Some(uuid) = &race.vm {
                    if let Err(e) = destroy_build_vm(&config, uuid).await {
                        warn!("Could not remove failed build VM {}: {:#}", uuid, e);
                    }
                }
                attempt += 1;
                continue;
            }
        }
        error!("Packer build failed: {}", e);
        status.status = WorkflowStatus::Failure;
        status.detail = format!("Packer error: {}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    };

    // Success: the XVA is exported, so the build VM and its disks can go. Failures keep them.
    match build_vm {
        Some(uuid) => {
            if let Err(e) = destroy_build_vm(&config, &uuid).await {
                warn!(
                    "Could not remove build VM {} from {}: {:#}",
                    uuid, config.xcpng_ip, e
                );
            }
        }
        None => warn!(
            "Packer never reported a VM uuid; nothing removed from {}",
            config.xcpng_ip
        ),
    }

    // ── PHASE 8: Locate XVA ───────────────────────────────────────────────────
    info!("PHASE 8: Locating generated XVA...");
    status.phase = "phase_8_locate_xva".to_string();
    status.detail = "Locating the exported XVA".to_string();
    status.write_to_file(STATUS_FILE)?;

    let xva_path = match locate_xva().await {
        Ok(p) => p,
        Err(e) => {
            status.status = WorkflowStatus::Failure;
            status.detail = format!("XVA not found: {}", e);
            status.write_to_file(STATUS_FILE)?;
            return Err(e);
        }
    };
    info!("XVA located: {}", xva_path.display());

    // Packer retains the diagnostic build VM name in ova.xml (#291).
    // Normalize the artifact before any release/upload; the live VM keeps its name.
    if let Err(e) = normalize_xva_label(&xva_path).await {
        status.status = WorkflowStatus::Failure;
        status.detail = format!("XVA label normalization failed: {:#}", e);
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 9: Create release and upload XVA ────────────────────────────────
    // FIX #11: was calling upload_to_github_release() which assumed a release
    //          already existed. Now we explicitly create (or reuse) one first.
    info!("PHASE 9: Creating GitHub Release on build-xoa-hl and uploading XVA...");
    status.phase = "phase_9_upload_asset".to_string();
    status.detail = "Creating the release and uploading the XVA".to_string();
    status.write_to_file(STATUS_FILE)?;

    let image_tag = generate_image_tag(&image_source_sha);
    let image_name = format!("XOA HomeLab Edition - {}", image_tag);

    let release = match create_github_release(
        &client,
        &image_tag,
        &image_name,
        &image_source_sha,
        &build_xoa_hl_head_sha,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            status.status = WorkflowStatus::Failure;
            status.detail = format!("Release creation failed: {}", e);
            status.set_component("xoa-image", WorkflowStatus::Failure, String::new());
            status.write_to_file(STATUS_FILE)?;
            return Err(e);
        }
    };
    let upload_url = release
        .upload_url
        .trim_end_matches("{?name,label}")
        .to_string();

    status.set_component(
        "xoa-image",
        WorkflowStatus::InProgress,
        release.html_url.clone(),
    );
    status.write_to_file(STATUS_FILE)?;

    let published = async {
        upload_asset(&client, &upload_url, &release.assets_url, &xva_path).await?;
        // Record only the RPM actually handed to Packer, after its image upload.
        let rpm_name = Path::new(&config.xoa_hl_rpm_url).file_name()
            .context("RPM URL has no filename")?.to_string_lossy();
        let body = format!(
            "XOA HomeLab Edition VM image\nSource commit (xoa-hl): {}\nSource commit (build-xoa-hl): {}\nxoa-hl RPM tag: `{}`\nxoa-hl RPM: `{}`\n",
            image_source_sha, build_xoa_hl_head_sha, rpm_tag, rpm_name
        );
        client.patch(&release.url).json(&release_patch(&release.tag_name, serde_json::json!({ "body": body })))
            .send().await?.error_for_status()?;
        publish_release(&client, &release).await
    }.await;
    let release_url = match published {
        Ok(url) => url,
        Err(e) => {
            status.status = WorkflowStatus::Failure;
            status.detail = format!("Asset upload or publication failed: {:#}", e);
            status.set_component(
                "xoa-image",
                WorkflowStatus::Failure,
                release.html_url.clone(),
            );
            status.write_to_file(STATUS_FILE)?;
            return Err(e);
        }
    };

    status.set_component("xoa-image", WorkflowStatus::Success, release_url.clone());

    // ── PHASE 10: Persist version state ──────────────────────────────────────
    info!("PHASE 10: Persisting version state...");
    status.phase = "phase_10_persist_state".to_string();
    status.detail = format!("Image {} published; recording it", image_tag);
    // The alert reads this file: without a write here it still showed phase 9 in progress (#108).
    status.write_to_file(STATUS_FILE)?;

    // A fallback image records the RPM's commit, so the next run retries HEAD.
    version_state.image_xoa_hl_sha = image_source_sha.clone();
    version_state.image_build_xoa_hl_sha = build_xoa_hl_head_sha.clone();
    version_state.image_tag = image_tag.clone(); // FIX #12: was never set
    version_state.image_rpm_tag = rpm_tag.clone();
    version_state.image_built_at = Some(Utc::now());
    // State is saved before the docs PR. If GitHub/CI fails, the next normal
    // no-change run (or --record-matrix) retries without rebuilding the XVA.
    let recorded = async {
        version_state
            .save()
            .context("Failed to persist version state")?;
        record_image_matrix(&client, &image_tag, &rpm_tag).await
    }
    .await;
    if let Err(e) = recorded {
        status.status = WorkflowStatus::Failure;
        status.detail = format!(
            "Image {} published, but recording it failed: {:#}",
            image_tag, e
        );
        status.write_to_file(STATUS_FILE)?;
        return Err(e);
    }

    // ── PHASE 11: Write final status ──────────────────────────────────────────
    info!("PHASE 11: Finalizing...");
    status.phase = "phase_11_finalize".to_string();
    status.status = WorkflowStatus::Success;
    status.detail = format!(
        "Build complete. Tag: {}. XVA: {}",
        image_tag,
        xva_path.display()
    );
    status.timestamp = Utc::now();
    status.write_to_file(STATUS_FILE)?;

    info!("XOA VM Agent completed successfully! Tag: {}", image_tag);
    Ok(())
}

/// Published provenance wins over mutable agent state. Reject malformed/duplicate markers.
fn parse_image_rpm_tag(body: &str) -> Result<Option<String>> {
    let markers: Vec<_> = body
        .lines()
        .filter(|l| l.starts_with("xoa-hl RPM tag:"))
        .collect();
    let filenames: Vec<_> = body
        .lines()
        .filter(|l| l.starts_with("xoa-hl RPM:"))
        .collect();
    if markers.is_empty() && filenames.is_empty() {
        return Ok(None);
    }
    if markers.len() != 1 {
        bail!("duplicate image RPM provenance");
    }
    if filenames.len() != 1
        || !filenames[0].starts_with("xoa-hl RPM: `xoa-hl-")
        || !filenames[0].ends_with(".rpm`")
    {
        bail!("missing or malformed image RPM filename");
    }
    let tag = markers[0]
        .strip_prefix("xoa-hl RPM tag: `")
        .and_then(|v| v.strip_suffix('`'))
        .context("malformed image RPM provenance")?;
    if !tag.starts_with('v')
        || !tag.contains("-ce")
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        bail!("invalid image RPM release tag");
    }
    Ok(Some(tag.to_string()))
}

async fn record_image_matrix(
    client: &GitHubClient,
    image_tag: &str,
    rpm_tag: &str,
) -> Result<bool> {
    let release = fetch_release_by_tag(client, "build-xoa-hl", image_tag)
        .await?
        .with_context(|| format!("published image {} not found", image_tag))?;
    if release.draft {
        bail!("image {} is still a draft", image_tag);
    }
    let images: Vec<_> = release
        .assets
        .iter()
        .filter(|asset| asset.name.ends_with(".xva") || asset.name.ends_with(".xva.gz"))
        .collect();
    if images.len() != 1 {
        bail!(
            "image {} has {} XVA assets; resolve #261 before recording it",
            image_tag,
            images.len()
        );
    }
    let published_tag = parse_image_rpm_tag(&release.body)?;
    let rpm_tag = published_tag.as_deref().unwrap_or(rpm_tag);
    if rpm_tag.is_empty() {
        warn!("Image {} predates recorded RPM provenance; leaving its RPM unknown. Rebuild to establish it.", image_tag);
        return Ok(false);
    }
    if let Some(filename) = release.body.lines().find_map(|l| {
        l.strip_prefix("xoa-hl RPM: `")
            .and_then(|v| v.strip_suffix('`'))
    }) {
        let actual = shared::github::fetch_release_rpm_name(client, "xoa-hl", rpm_tag).await?;
        if filename != format!("{}.rpm", actual) {
            bail!(
                "Image {} RPM filename disagrees with release {}",
                image_tag,
                rpm_tag
            );
        }
    }
    append_xoa_release_matrix_entry(client, image_tag, rpm_tag, &images[0].name).await?;
    append_changelog_entry(
        client,
        "build-xoa-hl",
        image_tag,
        &[("build-xoa-hl", image_tag), ("xoa-hl", rpm_tag)],
    )
    .await?;
    Ok(true)
}

// ── PHASE 2 helpers ───────────────────────────────────────────────────────────

/// Poll `releases/tags/{tag}` until the RPM asset shows up or `timeout`
/// elapses. Pushing the tag only starts the build, the release lands minutes
/// later, so the URL cannot be resolved before this returns.
async fn wait_for_rpm_release(
    client: &GitHubClient,
    tag: &str,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut attempt: u32 = 0;

    loop {
        attempt += 1;
        match fetch_release_by_tag(client, "xoa-hl", tag).await {
            Ok(Some(release)) => match rpm_asset_url(&release) {
                Some(url) => {
                    info!("Attempt {}: release {} carries its RPM", attempt, tag);
                    return Ok(url);
                }
                None => info!(
                    "Attempt {}: release {} published, no RPM asset yet",
                    attempt, tag
                ),
            },
            Ok(None) => info!("Attempt {}: no release on tag {} yet", attempt, tag),
            Err(e) => warn!("Attempt {}: could not read release {}: {}", attempt, tag, e),
        }

        if Instant::now() + RPM_RELEASE_POLL_INTERVAL >= deadline {
            bail!(
                "Timed out after {:?} waiting for the RPM asset on xoa-hl release {}",
                timeout,
                tag
            );
        }
        sleep(RPM_RELEASE_POLL_INTERVAL).await;
    }
}

/// Poll a run until it completes or `timeout` elapses.
/// Consecutive status-poll failures tolerated before giving up, GitHub API
/// blips are routine over a long monitor and must not abort the build.
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 5;

/// How a finished xoa-hl workflow run ended.
#[derive(Debug, PartialEq, Eq)]
enum WorkflowOutcome {
    Success,
    /// Completed without publishing: failure, cancelled, skipped, timed_out...
    Ended(String),
}

/// Map a `query_run_conclusion` answer to an outcome, `None` while still running.
fn workflow_outcome(conclusion: &str) -> Option<WorkflowOutcome> {
    match conclusion {
        "In Progress" => None,
        "success" | "Success" => Some(WorkflowOutcome::Success),
        other => Some(WorkflowOutcome::Ended(other.to_string())),
    }
}

/// A failed or skipped RPM build may fall back to the last published RPM only
/// when xoa-hl itself is unchanged, so an image never ships a stale xoa-hl change.
fn may_fall_back_to_last_rpm(xoa_hl_unchanged: bool) -> bool {
    xoa_hl_unchanged
}

/// Newest xoa-hl ce release that carries an RPM, whatever its version.
/// The list is newest first, so the first match wins.
fn newest_rpm_release(releases: &[ReleaseInfo]) -> Option<&ReleaseInfo> {
    releases
        .iter()
        .find(|r| parse_ce_tag(&r.tag_name).is_some() && rpm_asset_url(r).is_some())
}

/// Last published RPM release as `(tag, commit sha)`, the base for a fallback image.
async fn resolve_fallback_rpm(client: &GitHubClient) -> Result<(String, String)> {
    let releases = fetch_releases(client, "xoa-hl", XOA_HL_RELEASE_SCAN)
        .await
        .context("Could not list xoa-hl releases for the fallback")?;
    let release = newest_rpm_release(&releases)
        .context("No xoa-hl ce release carries an RPM to fall back on")?;
    let sha = fetch_tag_commit_sha(client, "xoa-hl", &release.tag_name)
        .await
        .with_context(|| format!("Could not resolve fallback tag {}", release.tag_name))?;
    Ok((release.tag_name.clone(), sha))
}

/// Block while any xoa-hl workflow run is queued or in progress, whoever
/// started it. Returns once the repo is idle, so the release list read next
/// is final. Consecutive API failures are tolerated like in `wait_for_workflow`.
async fn wait_for_xoa_hl_idle(client: &GitHubClient, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut poll_failures: u32 = 0;

    loop {
        match list_active_runs(client, "xoa-hl").await {
            Ok(active) if active.is_empty() => return Ok(()),
            Ok(active) => {
                poll_failures = 0;
                info!(
                    "xoa-hl has {} active workflow run(s), waiting: {}",
                    active.len(),
                    active.join(", ")
                );
            }
            Err(e) => {
                poll_failures += 1;
                warn!(
                    "xoa-hl active-run poll failed ({}/{}): {}",
                    poll_failures, MAX_CONSECUTIVE_POLL_FAILURES, e
                );
                if poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                    return Err(e).context("Failed to list active xoa-hl workflow runs");
                }
            }
        }

        if Instant::now() + IDLE_POLL_INTERVAL >= deadline {
            bail!(
                "Timed out after {:?} waiting for xoa-hl workflows to finish",
                timeout
            );
        }
        sleep(IDLE_POLL_INTERVAL).await;
    }
}

async fn wait_for_workflow(
    client: &GitHubClient,
    run_id: u64,
    run_url: &str,
    timeout: Duration,
) -> Result<WorkflowOutcome> {
    let deadline = Instant::now() + timeout;
    let mut poll_failures: u32 = 0;

    loop {
        if Instant::now() > deadline {
            bail!(
                "Timed out after {:?} waiting for xoa-hl workflow ({})",
                timeout,
                run_url
            );
        }

        sleep(Duration::from_secs(30)).await;

        let conclusion = match query_run_conclusion(client, "xoa-hl", run_id).await {
            Ok(c) => {
                poll_failures = 0;
                c
            }
            Err(e) => {
                poll_failures += 1;
                warn!(
                    "xoa-hl status poll failed ({}/{}): {}",
                    poll_failures, MAX_CONSECUTIVE_POLL_FAILURES, e
                );
                if poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                    return Err(e).context("Failed to query workflow conclusion");
                }
                continue;
            }
        };

        info!("xoa-hl workflow: {}", conclusion);

        if let Some(outcome) = workflow_outcome(&conclusion) {
            return Ok(outcome);
        }
    }
}

// ── Disk space ───────────────────────────────────────────────────────────────

const GIB: u64 = 1024 * 1024 * 1024;

/// Nearest existing ancestor: on a fresh host the build directory comes later.
fn existing_ancestor(path: &Path) -> &Path {
    path.ancestors()
        .find(|p| p.exists())
        .unwrap_or_else(|| Path::new("/"))
}

/// Available bytes from `df -Pk` output (one header line, one data line).
fn parse_df_available(df_text: &str) -> Result<u64> {
    let avail_kb = df_text
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|field| field.parse::<u64>().ok())
        .with_context(|| format!("Unreadable df output: {:?}", df_text))?;
    Ok(avail_kb * 1024)
}

fn require_free_space(avail_bytes: u64, min_free_disk_gb: u64) -> Result<()> {
    if avail_bytes < min_free_disk_gb * GIB {
        bail!(
            "Insufficient disk space, required {}GB, have {:.1}GB",
            min_free_disk_gb,
            // Rounded down, so a failing value never prints as the minimum.
            (avail_bytes as f64 / GIB as f64 * 10.0).floor() / 10.0,
        );
    }
    Ok(())
}

async fn check_disk_space(min_free_disk_gb: u64) -> Result<()> {
    info!("Checking disk space...");
    let df_out = AsyncCommand::new("df")
        .arg("-Pk")
        .arg(existing_ancestor(Path::new(BUILD_DIR)))
        .output()
        .await
        .context("Failed to run df")?;
    if !df_out.status.success() {
        bail!("df failed: {}", String::from_utf8_lossy(&df_out.stderr));
    }

    let avail_bytes = parse_df_available(&String::from_utf8_lossy(&df_out.stdout))?;
    require_free_space(avail_bytes, min_free_disk_gb)?;
    info!("Disk: {}GB available", avail_bytes / GIB);
    Ok(())
}

// ── PHASE 3: Validate Prerequisites ──────────────────────────────────────────

async fn validate_prerequisites(min_free_disk_gb: u64) -> Result<()> {
    // FIX #16: was using blocking std::process::Command throughout.
    //          All checks now use AsyncCommand so the executor is not blocked.

    // Check Packer binary
    info!("Checking Packer...");
    let packer_out = AsyncCommand::new("packer")
        .arg("version")
        .output()
        .await
        .context(
        "Packer binary not found, install from https://developer.hashicorp.com/packer/downloads",
    )?;

    if !packer_out.status.success() {
        bail!(
            "Packer version check failed: {}",
            String::from_utf8_lossy(&packer_out.stderr)
        );
    }
    info!(
        "Packer: {}",
        String::from_utf8_lossy(&packer_out.stdout).trim()
    );

    // Check xenserver plugin
    info!("Checking xenserver Packer plugin...");
    let plugin_out = AsyncCommand::new("packer")
        .arg("plugins")
        .arg("installed")
        .output()
        .await
        .context("Failed to list Packer plugins")?;

    if !String::from_utf8_lossy(&plugin_out.stdout).contains("xenserver") {
        bail!(
            "XCP-ng Packer plugin not installed.\n\
             Run: packer plugins install github.com/ddelnano/xenserver"
        );
    }
    info!("xenserver plugin: present");

    check_disk_space(min_free_disk_gb).await?;

    // FIX #14: was a stub that unconditionally logged "port available".
    //          Now attempts a real bind; if the port is already in use the bind fails.
    info!("Checking required ports...");
    let mut blocked: Vec<u16> = Vec::new();
    for &port in REQUIRED_PORTS {
        match TcpListener::bind(format!("0.0.0.0:{}", port)).await {
            Ok(_listener) => debug!("Port {} free", port),
            // listener drops here, releasing the port immediately
            Err(_) => blocked.push(port),
        }
    }
    if !blocked.is_empty() {
        bail!(
            "Required ports already in use: {:?}\n\
             Packer needs these free for its kickstart HTTP server.",
            blocked
        );
    }
    info!("All required ports are available");

    Ok(())
}

// ── PHASE 4: Sync repository ──────────────────────────────────────────────────

async fn sync_repository() -> Result<()> {
    let repo_path = Path::new(REPO_DIR);
    info!("Syncing {}", repo_path.display());

    if !repo_path.exists() {
        let status = AsyncCommand::new("git")
            .args([
                "clone",
                &format!("https://github.com/{}", BUILD_XOA_HL_REPO),
            ])
            .arg(repo_path)
            .status()
            .await
            .context("git clone failed")?;
        if !status.success() {
            bail!("git clone exited with {:?}", status.code());
        }
    } else {
        let fetch = AsyncCommand::new("git")
            .arg("fetch")
            .current_dir(repo_path)
            .status()
            .await
            .context("git fetch failed")?;
        if !fetch.success() {
            bail!("git fetch exited with {:?}", fetch.code());
        }

        let reset = AsyncCommand::new("git")
            .args(["reset", "--hard", "origin/main"])
            .current_dir(repo_path)
            .status()
            .await
            .context("git reset failed")?;
        if !reset.success() {
            bail!("git reset exited with {:?}", reset.code());
        }
    }

    info!("Repository synchronized");
    Ok(())
}

// ── PHASE 5: Resolve dynamic values ──────────────────────────────────────────

async fn resolve_dynamic_values(
    client: &GitHubClient,
    config: &mut BuildConfig,
    rpm_tag: &str,
) -> Result<()> {
    // systemd LoadCredential= files, or resolved environment variables under Jenkins.
    config.xcpng_password =
        load_credential("XCPNG_PASSWORD").context("XCPNG_PASSWORD credential missing")?;
    config.almalinux_root_password = load_credential("ALMALINUX_ROOT_PASSWORD")
        .context("ALMALINUX_ROOT_PASSWORD credential missing")?;

    info!("Resolving AlmaLinux ISO checksum...");
    config.almalinux_iso_checksum = resolve_almalinux_checksum()
        .await
        .context("Failed to resolve AlmaLinux checksum")?;
    info!("Checksum: {}", config.almalinux_iso_checksum);

    info!("Resolving xoa-hl RPM URL for release {}...", rpm_tag);
    config.xoa_hl_rpm_url = resolve_xoa_hl_rpm_url(client, rpm_tag)
        .await
        .context("Failed to resolve xoa-hl RPM URL")?;
    info!("RPM URL: {}", config.xoa_hl_rpm_url);
    config.xoa_hl_tag = rpm_tag.to_string();

    Ok(())
}

async fn resolve_almalinux_checksum() -> Result<String> {
    let iso_filename = "AlmaLinux-9-latest-x86_64-minimal.iso";
    let base = "https://repo.almalinux.org/almalinux/9/isos/x86_64";
    // A plain client: the AlmaLinux mirrors must never see the GitHub token.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("Failed to build the HTTP client for AlmaLinux")?;

    // Try BSD-style CHECKSUM first
    let checksum_url = format!("{}/CHECKSUM", base);
    if let Ok(res) = client.get(&checksum_url).send().await {
        if res.status().is_success() {
            let body = res.text().await?;
            for line in body.lines() {
                if line.contains(iso_filename) {
                    // BSD format: "SHA256 (filename) = <hash>"
                    if let Some(hash) = line.split_whitespace().last() {
                        if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                            return Ok(format!("sha256:{}", hash));
                        }
                    }
                }
            }
        }
    }

    // Fall back to GNU-style SHA256SUMS
    let sha256_url = format!("{}/SHA256SUMS", base);
    if let Ok(res) = client.get(&sha256_url).send().await {
        if res.status().is_success() {
            let body = res.text().await?;
            for line in body.lines() {
                if line.starts_with(|c: char| c.is_ascii_hexdigit()) && line.contains(iso_filename)
                {
                    // GNU format: "<hash>  filename"
                    if let Some(hash) = line.split_whitespace().next() {
                        if hash.len() == 64 {
                            return Ok(format!("sha256:{}", hash));
                        }
                    }
                }
            }
        }
    }

    bail!("Could not resolve AlmaLinux ISO checksum from official sources");
}

/// Resolve the RPM published on the exact release this run builds against.
///
/// Scanning the release list for the first `.rpm` asset is wrong: GitHub
/// returns assets oldest-first, so that selected a months-old RPM. The tag is
/// authoritative, and the filename is read from the asset, never predicted.
async fn resolve_xoa_hl_rpm_url(client: &GitHubClient, tag: &str) -> Result<String> {
    let release = fetch_release_by_tag(client, "xoa-hl", tag)
        .await
        .with_context(|| format!("Failed to fetch xoa-hl release {}", tag))?
        .ok_or_else(|| anyhow::anyhow!("xoa-hl has no release on tag {}", tag))?;

    rpm_asset_url(&release)
        .ok_or_else(|| anyhow::anyhow!("xoa-hl release {} carries no .rpm asset", tag))
}

// ── PHASE 6: Generate build files ─────────────────────────────────────────────

async fn generate_build_files(build_dir: &Path, config: &BuildConfig) -> Result<()> {
    info!("Creating build directory: {}", build_dir.display());
    async_fs::create_dir_all(build_dir.join("patches")).await?;
    async_fs::create_dir_all(build_dir.join("scripts")).await?;
    async_fs::create_dir_all(build_dir.join("systemd")).await?;

    info!("Generating inst.ks...");
    async_fs::write(build_dir.join("inst.ks"), generate_kickstart(config)?).await?;

    info!("Generating almalinux-build.json...");
    async_fs::write(
        build_dir.join("almalinux-build.json"),
        generate_packer_template(config),
    )
    .await?;

    // Required image security helpers must never be silently skipped.
    copy_provisioning_files(Path::new(REPO_DIR), build_dir).await?;

    info!("Build files generated");
    Ok(())
}

async fn copy_provisioning_files(repo: &Path, build_dir: &Path) -> Result<()> {
    for script in [
        "scripts/xoa-first-boot.sh",
        "scripts/xoa-credentials.sh",
        "scripts/xoa-apply-credentials.mjs",
        "scripts/xoa-finalize-state.sh",
        "systemd/xoa-first-boot.service",
        "systemd/xoa-credentials.service",
    ] {
        let src = repo.join(script);
        let dst = build_dir.join(script);
        async_fs::create_dir_all(dst.parent().unwrap()).await?;
        async_fs::copy(&src, &dst)
            .await
            .with_context(|| format!("Required provisioning file unavailable: {}", script))?;
        info!("Copied {}", script);
    }
    Ok(())
}

/// Kickstart splits lines like a shell, so a plaintext password with #, quotes or spaces breaks.
fn kickstart_root_hash(password: &str) -> Result<String> {
    sha_crypt::sha512_simple(password, &sha_crypt::Sha512Params::default())
        .map_err(|e| anyhow::anyhow!("Failed to hash the AlmaLinux root password: {:?}", e))
}

fn generate_kickstart(config: &BuildConfig) -> Result<String> {
    let rootpw = kickstart_root_hash(&config.almalinux_root_password)?;
    Ok(format!(
        r#"# AlmaLinux {ver} Minimal Kickstart, XOA HomeLab Edition
lang en_US.UTF-8
keyboard us
network --onboot yes --device eth0 --bootproto dhcp
rootpw --iscrypted --allow-ssh {rootpw}
timezone Asia/Tokyo --utc
selinux --disabled
firewall --disabled
bootloader --location=mbr --boot-drive=xvda
zerombr
clearpart --all --initlabel
part /boot --fstype="ext4" --size=1024
part / --fstype="ext4" --size=1 --grow
reboot

%packages --excludedocs --exclude-weakdeps
@^minimal-environment
@core
chrony
openssh-server
openssh-clients
curl
tar
net-tools
iproute
-linux-firmware
-*-firmware
-lvm2
-dracut-config-rescue
-tuned
-microcode_ctl
-plymouth*
%end

%post --log=/root/ks-post.log
sed -i 's/^SELINUX=.*/SELINUX=disabled/' /etc/selinux/config
systemctl disable network 2>/dev/null || true
systemctl enable NetworkManager --now
systemctl enable sshd --now
sed -i 's/^#PermitRootLogin.*/PermitRootLogin yes/' /etc/ssh/sshd_config
sed -i 's/^PasswordAuthentication.*/PasswordAuthentication yes/' /etc/ssh/sshd_config
systemctl restart sshd
systemctl enable chronyd --now
echo "tsflags=nodocs" >> /etc/dnf/dnf.conf
echo "install_weak_deps=False" >> /etc/dnf/dnf.conf
dnf install -y epel-release
dnf install -y wget nc vim
groupadd -f xo
useradd -m -g xo -s /bin/bash xo
usermod -aG wheel xo
%end
"#,
        ver = ALMALINUX_VERSION,
        rootpw = rootpw,
    ))
}

/// Same line as build-xoa-hl's setup-xoa-builder.sh; the XOA-HL About page shows it (xcp-hl#220).
fn release_stamp_command(xoa_hl_tag: &str) -> String {
    format!(
        "rel=$(rpm -q --qf '%{{RELEASE}}' xoa-hl); sha=$(echo $rel | cut -d. -f2); \
         echo \"built $(date -u +%F), commit ${{sha#g}}, release {xoa_hl_tag}\" > /etc/xoa-hl-vm-release"
    )
}

/// keep_vm "always": the plugin ignores -on-error, so the agent destroys the VM itself on success.
fn generate_packer_template(config: &BuildConfig) -> String {
    format!(
        r#"{{
  "builders": [{{
    "type": "xenserver-iso",
    "remote_host": "{xcpng_ip}",
    "remote_username": "{xcpng_user}",
    "remote_password": {xcpng_pass},
    "iso_url": "{iso_url}",
    "iso_checksum": "{iso_chk}",{iso_name}
    "sr_name": "{sr_name}",
    "sr_iso_name": {sr_iso_name},
    "vm_name": "{vm_name}",
    "vm_description": "XOA HomeLab Edition, AlmaLinux {ver}",
    "disk_size": {disk_mb},
    "vm_memory": {mem_mb},
    "http_directory": ".",
    "network_names": [{net}],
    "boot_command": [
      "<wait5><esc><wait>",
      "linux inst.ks=http://{{{{ .HTTPIP }}}}:{{{{ .HTTPPort }}}}/inst.ks inst.text<enter>"
    ],
    "boot_wait": "15s",
    "ssh_username": "root",
    "ssh_password": {rootpw},
    "ssh_timeout": "30m",
    "format": "xva_compressed",
    "keep_vm": "always",
    "skip_set_template": "true",
    "output_directory": "{output_dir}"
  }}],
  "provisioners": [
    {{"type":"shell","inline":["dnf update -y"]}},
    {{"type":"shell","inline":[
      "wget -q {xe_xenstore_url} -O /tmp/xe-guest-utilities-xenstore.rpm",
      "wget -q {xe_url} -O /tmp/xe-guest-utilities.rpm",
      "dnf install -y /tmp/xe-guest-utilities-xenstore.rpm /tmp/xe-guest-utilities.rpm",
      "rm -f /tmp/xe-guest-utilities*.rpm"
    ]}},
    {{"type":"shell","inline":[
      "curl -fsSL https://rpm.nodesource.com/setup_24.x | bash -",
      "dnf install -y nodejs"
    ]}},
    {{"type":"shell","inline":[
      "curl -fsSL '{rpm_url}' -o /tmp/xoa-hl.rpm",
      "dnf install -y /tmp/xoa-hl.rpm",
      "rm -f /tmp/xoa-hl.rpm"
    ]}},
    {{"type":"shell","inline":[
      {stamp},
      "cat /etc/xoa-hl-vm-release"
    ]}},
    {{"type":"file","source":"scripts/xoa-first-boot.sh","destination":"/root/xoa-first-boot.sh"}},
    {{"type":"file","source":"scripts/xoa-credentials.sh","destination":"/root/xoa-credentials.sh"}},
    {{"type":"file","source":"scripts/xoa-apply-credentials.mjs","destination":"/root/xoa-apply-credentials.mjs"}},
    {{"type":"file","source":"scripts/xoa-finalize-state.sh","destination":"/root/xoa-finalize-state.sh"}},
    {{"type":"file","source":"systemd/xoa-first-boot.service","destination":"/etc/systemd/system/xoa-first-boot.service"}},
    {{"type":"file","source":"systemd/xoa-credentials.service","destination":"/etc/systemd/system/xoa-credentials.service"}},
    {{"type":"shell","inline":[
      "chmod +x /root/xoa-first-boot.sh /root/xoa-credentials.sh",
      "systemctl daemon-reload",
      "systemctl enable xoa-first-boot.service xoa-credentials.service"
    ]}},
    {{"type":"shell","inline":[
      "dnf remove -y firewalld firewalld-filesystem python3-firewall selinux-policy selinux-policy-targeted policycoreutils",
      "dnf remove -y $(dnf repoquery --installonly --latest-limit=-1 -q) || true",
      "dnf remove -y linux-firmware 2>/dev/null || true",
      "dnf mark install nfs-utils cifs-utils || true",
      "dnf autoremove -y",
      "dnf clean all",
      "rm -rf /var/cache/dnf/ /var/log/*.log /var/log/journal/* /var/lib/dnf/history* /usr/share/doc/* /usr/share/man/* /usr/share/info/* /usr/share/licenses/*",
      "rm -f /boot/*rescue*",
      "echo -n > /etc/machine-id"
    ]}},
    {{"type":"shell","inline":["bash /root/xoa-finalize-state.sh"]}}
  ]
}}"#,
        xcpng_ip = config.xcpng_ip,
        xcpng_user = config.xcpng_user,
        // Values that may hold quotes or backslashes go in JSON-encoded, quotes included.
        xcpng_pass = serde_json::Value::from(config.xcpng_password.as_str()),
        iso_url = config.almalinux_iso_url,
        iso_chk = config.almalinux_iso_checksum,
        // iso_name makes the plugin skip download and upload and attach that disk instead.
        iso_name = if config.reuse_iso_vdi {
            format!(
                "\n    \"iso_name\": {},",
                serde_json::Value::from(iso_vdi_name(
                    &config.almalinux_iso_url,
                    &config.almalinux_iso_checksum
                ))
            )
        } else {
            String::new()
        },
        sr_name = config.sr_name,
        // Empty means the pool default SR to the plugin, so name sr_name instead.
        sr_iso_name = serde_json::Value::from(if config.iso_upload_sr.is_empty() {
            config.sr_name.as_str()
        } else {
            config.iso_upload_sr.as_str()
        }),
        vm_name = config.vm_name,
        disk_mb = config.vm_disk_size_mb,
        mem_mb = config.vm_memory_mb,
        ver = ALMALINUX_VERSION,
        net = serde_json::Value::from(config.vm_network_name.as_str()),
        rootpw = serde_json::Value::from(config.almalinux_root_password.as_str()),
        xe_xenstore_url = config.xe_guest_utilities_xenstore_url,
        xe_url = config.xe_guest_utilities_url,
        rpm_url = config.xoa_hl_rpm_url,
        stamp = serde_json::Value::from(release_stamp_command(&config.xoa_hl_tag)),
        output_dir = OUTPUT_DIR,
    )
}

// ── PHASE 7: Run Packer ───────────────────────────────────────────────────────

/// Runs Packer; returns the uuid of the VM it created, read from its "Created instance" line.
/// Stream-rewrite only ova.xml, preserving disk/checksum bytes and gzip mode.
/// Embedded in the agent so a stale build-xoa-hl checkout cannot omit the fix.
async fn normalize_xva_label(path: &Path) -> Result<()> {
    let output = tokio::time::timeout(
        Duration::from_secs(900),
        AsyncCommand::new("python3")
            .args(["-I", "-c", include_str!("normalize_xva.py")])
            .arg(path)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("XVA label normalization timed out")?
    .context("Failed to run XVA label normalizer")?;
    if !output.status.success() {
        bail!(
            "XVA label normalization failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    info!("{}", String::from_utf8_lossy(&output.stdout).trim());
    Ok(())
}

async fn run_packer(build_dir: &Path) -> Result<Option<String>> {
    let packer_file = build_dir.join("almalinux-build.json");

    // Validate first, cheap and catches template errors before a long build
    info!("Running packer validate...");
    let validate = AsyncCommand::new("packer")
        .arg("validate")
        .arg(&packer_file)
        .current_dir(build_dir)
        .output()
        .await
        .context("Failed to run packer validate")?;

    if !validate.status.success() {
        bail!(
            "Packer validate failed:\n{}",
            String::from_utf8_lossy(&validate.stderr)
        );
    }
    info!("Packer validate passed");

    info!(
        "Running packer build (timeout: {} min)...",
        PACKER_TIMEOUT.as_secs() / 60
    );
    let start = Instant::now();

    let mut child = AsyncCommand::new("packer")
        .arg("build")
        // FIX #10: was "-on-error=ask" which blocks on stdin forever in automation.
        //          The xenserver plugin ignores -on-error; keep_vm decides what stays on failure.
        .arg("-on-error=abort")
        .arg(&packer_file)
        .current_dir(build_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn packer build")?;

    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let instance = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let instance_seen = instance.clone();
    let vnc_race = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let vnc_race_seen = vnc_race.clone();

    // Stream packer output to the agent log without blocking the wait
    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    info!("[packer] {}", line.trim_end());
                    if let Some(uuid) = parse_created_instance(&line) {
                        *instance_seen.lock().unwrap() = Some(uuid);
                    }
                    if line.contains(PACKER_VNC_RACE) {
                        vnc_race_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    error!("packer stdout read error: {}", e);
                    break;
                }
            }
        }
    });

    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => warn!("[packer:err] {}", line.trim_end()),
                Err(e) => {
                    error!("packer stderr read error: {}", e);
                    break;
                }
            }
        }
    });

    let build_result = tokio::time::timeout(PACKER_TIMEOUT, child.wait()).await;

    // Drain the output before reading what it reported; a failed build exits within seconds.
    let mut stdout_task = stdout_task;
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut stdout_task).await;
    stdout_task.abort();
    stderr_task.abort();

    match build_result {
        Ok(Ok(exit)) if exit.success() => {
            info!("Packer build finished in {:?}", start.elapsed());
            Ok(instance.lock().unwrap().clone())
        }
        Ok(Ok(_)) if vnc_race.load(std::sync::atomic::Ordering::Relaxed) => Err(PackerVncRace {
            vm: instance.lock().unwrap().clone(),
        }
        .into()),
        Ok(Ok(exit)) => {
            bail!("Packer build failed (exit code: {:?})", exit.code());
        }
        Ok(Err(e)) => {
            bail!("Packer process error: {}", e);
        }
        Err(_timeout) => {
            // FIX #10 (continued): SIGTERM first, wait grace period, then SIGKILL.
            warn!(
                "Packer timed out after {:?}, sending SIGTERM...",
                PACKER_TIMEOUT
            );

            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // Safety: kill(2) is async-signal-safe; pid is valid.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            }

            match tokio::time::timeout(PACKER_SIGTERM_GRACE, child.wait()).await {
                Ok(_) => info!("Packer exited after SIGTERM"),
                Err(_) => {
                    warn!("Packer did not exit after SIGTERM, sending SIGKILL");
                    let _ = child.kill().await;
                }
            }

            bail!("Packer build timed out after {:?}", PACKER_TIMEOUT);
        }
    }
}

/// Packer prints `Created instance '<uuid>'`, wrapped in ANSI colour codes.
fn parse_created_instance(line: &str) -> Option<String> {
    let rest = line.split("Created instance '").nth(1)?;
    let uuid = rest.split('\'').next()?;
    (uuid.len() == 36 && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .then(|| uuid.to_string())
}

/// One XAPI JSON-RPC call; XAPI answers errors inside a 200 response.
async fn xapi_call(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let body = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    let reply: serde_json::Value = client
        .post(url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("XAPI {} request failed", method))?
        .json()
        .await
        .with_context(|| format!("XAPI {} reply unreadable", method))?;
    if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
        bail!("XAPI {} failed: {}", method, err);
    }
    Ok(reply
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

/// ISO file name without ".iso", e.g. "AlmaLinux-9-latest-x86_64-minimal".
fn iso_stem(iso_url: &str) -> &str {
    let path = iso_url.split(['?', '#']).next().unwrap_or(iso_url);
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".iso").unwrap_or(file)
}

/// ISO disk name on the build host, keyed on the checksum: Packer reuses it until the ISO changes.
fn iso_vdi_name(iso_url: &str, checksum: &str) -> String {
    let hex = checksum.rsplit(':').next().unwrap_or(checksum);
    format!("{}-{}.iso", iso_stem(iso_url), &hex[..12.min(hex.len())])
}

/// An older, detached ISO upload of the same image (plugin marker temp=temp), not the current one.
fn is_stale_iso_upload(record: &serde_json::Value, stem: &str, current: &str) -> bool {
    let name = record["name_label"].as_str().unwrap_or("");
    let family = name == format!("{stem}.iso")
        || (name.starts_with(&format!("{stem}-")) && name.ends_with(".iso"));
    let temp = record["other_config"]["temp"].as_str() == Some("temp");
    let detached = record["VBDs"].as_array().is_some_and(|v| v.is_empty());
    family && temp && detached && name != current
}

/// Logs in to the build host's XAPI; returns the client, the JSON-RPC URL and the session.
async fn xapi_login(config: &BuildConfig) -> Result<(reqwest::Client, String, String)> {
    // XCP-ng hosts use a self-signed certificate, as Packer's own XAPI client accepts.
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(60))
        .build()?;
    let url = format!("https://{}/jsonrpc", config.xcpng_ip);
    let session = xapi_call(
        &client,
        &url,
        "session.login_with_password",
        serde_json::json!([
            config.xcpng_user,
            config.xcpng_password,
            "1.0",
            "xoa-vm-agent"
        ]),
    )
    .await?;
    let s = session
        .as_str()
        .context("XAPI session is not a string")?
        .to_string();
    Ok((client, url, s))
}

/// Where Packer uploads the ISO, decided from the host's SR and PBD records.
#[derive(Debug, Clone, PartialEq, Eq)]
enum IsoTarget {
    /// The ISO SR exists and is attached; `free` is None when the SR cannot tell.
    Library { sr: String, free: Option<u64> },
    /// No SR has the ISO SR name (or SR_ISO_NAME is empty): upload to sr_name.
    Fallback,
}

/// Free bytes of an SR record; None when XAPI reports an unknown size (-1).
fn sr_free_bytes(record: &serde_json::Value) -> Option<u64> {
    let size = record["physical_size"].as_i64()?;
    let used = record["physical_utilisation"].as_i64()?;
    (size >= 0 && used >= 0).then(|| size.saturating_sub(used) as u64)
}

/// Falls back to `fallback` only when no SR is named `name`; one that is not attached is an error.
fn find_iso_library(
    srs: &serde_json::Value,
    pbds: &serde_json::Value,
    name: &str,
    fallback: &str,
) -> Result<IsoTarget> {
    if name.is_empty() {
        return Ok(IsoTarget::Fallback);
    }
    let named: Vec<_> = srs
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, r)| r["name_label"].as_str() == Some(name))
        .collect();
    let (sr, record) = match named.as_slice() {
        [] => return Ok(IsoTarget::Fallback),
        [one] => *one,
        many => bail!(
            "{} SRs are named {:?}; Packer needs a unique ISO SR name. \
             Rename the extra ones or set SR_ISO_NAME",
            many.len(),
            name
        ),
    };
    let pbd_refs: Vec<&str> = record["PBDs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str())
        .collect();
    let attached = pbd_refs
        .iter()
        .any(|p| pbds[*p]["currently_attached"].as_bool() == Some(true));
    if !attached {
        bail!(
            "SR {:?} exists but is not attached (no plugged PBD), so the ISO cannot be uploaded \
             there. The build does not fall back to {:?} for an SR that exists. Plug it with \
             `xe pbd-plug uuid=<PBD uuid>` (see `xe pbd-list sr-name-label={:?}`) and run again",
            name,
            fallback,
            name
        );
    }
    Ok(IsoTarget::Library {
        sr: sr.clone(),
        free: sr_free_bytes(record),
    })
}

/// Fails when the ISO SR is known to lack room for the ISO; an unknown size on either side passes.
fn require_iso_room(name: &str, free: Option<u64>, iso_bytes: Option<u64>) -> Result<()> {
    let gb = |b: u64| (b as f64 / GIB as f64 * 10.0).floor() / 10.0;
    match (free, iso_bytes) {
        (Some(free), Some(iso)) if free < iso => bail!(
            "SR {:?} has {:.1} GB free but the ISO needs {:.1} GB ({} bytes). The build does not \
             fall back to another SR when the ISO SR exists. Free space by deleting ISOs you no \
             longer need: `xe vdi-list sr-name-label={:?} params=uuid,name-label,virtual-size`, \
             then `xe vdi-destroy uuid=<uuid>` (on the built-in library the files are in {}; \
             run `xe sr-scan` after removing one by hand), then run again",
            name,
            gb(free),
            (iso as f64 / GIB as f64 * 10.0).ceil() / 10.0,
            iso,
            name,
            ISO_LIBRARY_DIR
        ),
        _ => Ok(()),
    }
}

/// Host ref and directory of an attached built-in library PBD; None for other ISO SRs.
fn library_mount(record: &serde_json::Value, pbds: &serde_json::Value) -> Option<(String, String)> {
    let managed = record["other_config"]["xcp-hl-managed"].as_str() == Some("iso-store");
    record["PBDs"]
        .as_array()?
        .iter()
        .filter_map(|p| p.as_str())
        .map(|p| &pbds[p])
        .find_map(|pbd| {
            let location = trim_dir(pbd["device_config"]["location"].as_str().unwrap_or(""));
            let ours = managed || location == ISO_LIBRARY_DIR;
            (pbd["currently_attached"].as_bool() == Some(true) && ours).then(|| {
                let dir = if location.is_empty() {
                    ISO_LIBRARY_DIR
                } else {
                    location
                };
                (
                    pbd["host"].as_str().unwrap_or("").to_string(),
                    dir.to_string(),
                )
            })
        })
}

/// The path without trailing slashes, so `/x/` and `/x` compare equal; `/` stays `/`.
fn trim_dir(path: &str) -> &str {
    match path.trim_end_matches('/') {
        "" if path.starts_with('/') => "/",
        trimmed => trimmed,
    }
}

/// Every mountpoint in the lsblk.py reply, children included. Reads `mountpoint` and newer `mountpoints`.
fn mountpoints(lsblk: &str) -> Result<Vec<String>> {
    let tree: serde_json::Value =
        serde_json::from_str(lsblk).context("lsblk.py reply is not JSON")?;
    let mut todo: Vec<&serde_json::Value> = tree["blockdevices"]
        .as_array()
        .context("lsblk.py reply has no blockdevices")?
        .iter()
        .collect();
    let mut found = Vec::new();
    let mut has_field = false;
    while let Some(dev) = todo.pop() {
        has_field |= dev.get("mountpoint").is_some() || dev.get("mountpoints").is_some();
        let single = dev["mountpoint"].as_str().into_iter();
        let many = dev["mountpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m.as_str());
        found.extend(
            single
                .chain(many)
                .filter(|m| !m.is_empty())
                .map(|m| trim_dir(m).to_string()),
        );
        todo.extend(dev["children"].as_array().into_iter().flatten());
    }
    // An unknown reply format must only warn, never stop a build whose library is mounted.
    if !has_field {
        bail!("lsblk.py reply has no mountpoint field");
    }
    Ok(found)
}

/// Fails when no partition is mounted on the library's directory: uploads would fill dom0's root.
fn require_mounted(name: &str, dir: &str, mounts: &[String]) -> Result<()> {
    if mounts.iter().any(|m| trim_dir(m) == trim_dir(dir)) {
        return Ok(());
    }
    bail!(
        "SR {:?} is attached but no partition is mounted on {}, so an upload would fill the \
         dom0 root filesystem. The build does not fall back to another SR when the ISO SR \
         exists. On the host run `mount {}` (it is in /etc/fstab), then \
         `xe sr-scan uuid=$(xe sr-list name-label={:?} --minimal)`, and run again",
        name,
        dir,
        dir,
        name
    )
}

/// Checks the library's mount with the stock lsblk.py plugin; a host without it only warns.
async fn check_library_mounted(
    client: &reqwest::Client,
    url: &str,
    s: &str,
    name: &str,
    host: &str,
    dir: &str,
) -> Result<()> {
    let params = serde_json::json!([s, host, "lsblk.py", "list_block_devices", {}]);
    let mounts = match xapi_call(client, url, "host.call_plugin", params).await {
        Ok(reply) => mountpoints(reply.as_str().unwrap_or("")),
        Err(e) => Err(e),
    };
    match mounts {
        Ok(mounts) => require_mounted(name, dir, &mounts),
        Err(e) => {
            warn!(
                "Mount check of {:?} skipped, lsblk.py plugin failed: {:#}",
                name, e
            );
            Ok(())
        }
    }
}

/// Size of the ISO from a HEAD request; None when the server does not say.
async fn iso_download_size(iso_url: &str) -> Option<u64> {
    // A plain client: the GitHub client would send its token to the mirror.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .ok()?;
    let res = client.head(iso_url).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    // Read the header itself: reqwest reports 0 for the empty body of a HEAD reply.
    res.headers()
        .get(reqwest::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// Reads the host's SRs and PBDs and picks the upload SR; refreshes the library's free space first.
async fn resolve_iso_target(
    client: &reqwest::Client,
    url: &str,
    s: &str,
    config: &BuildConfig,
) -> Result<IsoTarget> {
    let srs = xapi_call(client, url, "SR.get_all_records", serde_json::json!([s])).await?;
    let pbds = xapi_call(client, url, "PBD.get_all_records", serde_json::json!([s])).await?;
    let target = find_iso_library(&srs, &pbds, &config.sr_iso_name, &config.sr_name)?;
    let IsoTarget::Library { sr, free } = target else {
        return Ok(IsoTarget::Fallback);
    };
    if let Some((host, dir)) = library_mount(&srs[&sr], &pbds) {
        check_library_mounted(client, url, s, &config.sr_iso_name, &host, &dir).await?;
    }
    // XAPI only updates physical_utilisation on a scan.
    let free = match xapi_call(client, url, "SR.scan", serde_json::json!([s, sr])).await {
        Ok(_) => {
            let record =
                xapi_call(client, url, "SR.get_record", serde_json::json!([s, sr])).await?;
            sr_free_bytes(&record)
        }
        Err(e) => {
            warn!(
                "SR.scan of {:?} failed, using its last known size: {:#}",
                config.sr_iso_name, e
            );
            free
        }
    };
    Ok(IsoTarget::Library { sr, free })
}

/// Before Packer: pick the ISO upload SR, drop older detached uploads, reuse the checksum-named disk.
/// SR errors (library not attached, too small) are fatal; a failed disk lookup only costs an upload.
async fn prepare_iso_vdi(config: &mut BuildConfig) -> Result<()> {
    let (client, url, s) = xapi_login(config).await?;
    let result = prepare_iso_vdi_in(&client, &url, &s, config).await;
    let _ = xapi_call(&client, &url, "session.logout", serde_json::json!([s])).await;
    result
}

/// prepare_iso_vdi on an open XAPI session; the live tests call it directly.
async fn prepare_iso_vdi_in(
    client: &reqwest::Client,
    url: &str,
    s: &str,
    config: &mut BuildConfig,
) -> Result<()> {
    {
        let target = resolve_iso_target(client, url, s, config).await?;
        config.iso_upload_sr = match &target {
            IsoTarget::Library { .. } => config.sr_iso_name.clone(),
            IsoTarget::Fallback => {
                if config.sr_iso_name.is_empty() {
                    info!("SR_ISO_NAME is empty: the ISO goes to {:?}", config.sr_name);
                } else {
                    warn!(
                        "No SR named {:?} on {}: the ISO goes to {:?} instead",
                        config.sr_iso_name, config.xcpng_ip, config.sr_name
                    );
                }
                config.sr_name.clone()
            }
        };

        if let Err(e) = find_reusable_iso(client, url, s, config).await {
            config.reuse_iso_vdi = false;
            warn!(
                "Could not check the ISO disk on {}: {:#}",
                config.xcpng_ip, e
            );
        }

        if let (IsoTarget::Library { free, .. }, false) = (&target, config.reuse_iso_vdi) {
            let iso_bytes = iso_download_size(&config.almalinux_iso_url).await;
            if iso_bytes.is_none() || free.is_none() {
                warn!(
                    "Free space check of {:?} skipped: ISO size {:?}, SR free {:?}",
                    config.sr_iso_name, iso_bytes, free
                );
            }
            require_iso_room(&config.sr_iso_name, *free, iso_bytes)?;
        }
        info!(
            "ISO upload SR on {}: {:?}",
            config.xcpng_ip, config.iso_upload_sr
        );
        Ok(())
    }
}

/// Drops older detached ISO uploads on any SR, and reuses the checksum-named disk wherever it is.
async fn find_reusable_iso(
    client: &reqwest::Client,
    url: &str,
    s: &str,
    config: &mut BuildConfig,
) -> Result<()> {
    let iso = iso_vdi_name(&config.almalinux_iso_url, &config.almalinux_iso_checksum);
    let stem = iso_stem(&config.almalinux_iso_url);
    let records = xapi_call(client, url, "VDI.get_all_records", serde_json::json!([s])).await?;
    let mut removed = 0;
    let mut current = 0;
    for (vdi, record) in records.as_object().into_iter().flatten() {
        if record["name_label"].as_str() == Some(iso.as_str()) {
            current += 1;
        } else if is_stale_iso_upload(record, stem, &iso) {
            xapi_call(client, url, "VDI.destroy", serde_json::json!([s, vdi])).await?;
            removed += 1;
        }
    }
    // The plugin refuses a name held by two disks, so only an unambiguous one is reused.
    config.reuse_iso_vdi = current == 1;
    info!(
        "ISO disk {:?} on {}: {}; removed {} older upload(s)",
        iso,
        config.xcpng_ip,
        if config.reuse_iso_vdi {
            "reused, no upload"
        } else {
            "absent, Packer uploads it"
        },
        removed
    );
    Ok(())
}

/// Destroys the Packer VM `uuid` and its disks, keeping the current ISO upload for the next build.
async fn destroy_build_vm(config: &BuildConfig, uuid: &str) -> Result<()> {
    let (client, url, s) = xapi_login(config).await?;

    let result = async {
        let vm = xapi_call(
            &client,
            &url,
            "VM.get_by_uuid",
            serde_json::json!([s, uuid]),
        )
        .await?;
        let mut vdis = Vec::new();
        let vbds = xapi_call(&client, &url, "VM.get_VBDs", serde_json::json!([s, vm])).await?;
        let iso = iso_vdi_name(&config.almalinux_iso_url, &config.almalinux_iso_checksum);
        for vbd in vbds.as_array().into_iter().flatten() {
            let vdi = xapi_call(&client, &url, "VBD.get_VDI", serde_json::json!([s, vbd])).await?;
            if vdi.as_str().is_some_and(|r| r != "OpaqueRef:NULL") {
                let name = xapi_call(
                    &client,
                    &url,
                    "VDI.get_name_label",
                    serde_json::json!([s, vdi]),
                )
                .await?;
                if name.as_str() != Some(iso.as_str()) {
                    vdis.push(vdi);
                }
            }
        }
        // Already halted after the export; a failed shutdown only means that.
        let _ = xapi_call(
            &client,
            &url,
            "VM.hard_shutdown",
            serde_json::json!([s, vm]),
        )
        .await;
        xapi_call(&client, &url, "VM.destroy", serde_json::json!([s, vm])).await?;
        for vdi in &vdis {
            xapi_call(&client, &url, "VDI.destroy", serde_json::json!([s, vdi])).await?;
        }
        info!(
            "Removed build VM {} and {} disk(s) from {}",
            uuid,
            vdis.len(),
            config.xcpng_ip
        );

        // A fresh upload carries the URL's file name; give it the checksum name so the next build reuses it.
        if !config.reuse_iso_vdi {
            let stem = iso_stem(&config.almalinux_iso_url);
            let plain = format!("{}.iso", stem);
            let records =
                xapi_call(&client, &url, "VDI.get_all_records", serde_json::json!([s])).await?;
            let named = |n: &str| {
                records
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(_, r)| r["name_label"].as_str() == Some(n))
                    .map(|(v, r)| (v.clone(), r.clone()))
                    .collect::<Vec<_>>()
            };
            let uploads: Vec<_> = named(&plain)
                .into_iter()
                .filter(|(_, r)| r["other_config"]["temp"].as_str() == Some("temp"))
                .filter(|(_, r)| r["VBDs"].as_array().is_some_and(|v| v.is_empty()))
                .collect();
            if uploads.len() == 1 && named(&iso).is_empty() {
                xapi_call(
                    &client,
                    &url,
                    "VDI.set_name_label",
                    serde_json::json!([s, uploads[0].0, iso]),
                )
                .await?;
                info!(
                    "Kept the uploaded ISO disk on {} as {:?} for the next build",
                    config.xcpng_ip, iso
                );
            } else {
                warn!(
                    "Found {} fresh ISO upload(s) named {:?}; none renamed",
                    uploads.len(),
                    plain
                );
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    let _ = xapi_call(&client, &url, "session.logout", serde_json::json!([s])).await;
    result
}

// ── PHASE 8: Locate XVA ───────────────────────────────────────────────────────

async fn locate_xva() -> Result<PathBuf> {
    let output_dir = Path::new(OUTPUT_DIR);

    if !output_dir.exists() {
        bail!("Output directory {} does not exist", output_dir.display());
    }

    // Step 1: collect candidate paths
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut dir = async_fs::read_dir(output_dir)
        .await
        .with_context(|| format!("Cannot read output dir {}", output_dir.display()))?;

    while let Some(entry) = dir.next_entry().await? {
        let path = entry.path();
        let name = path.to_string_lossy();
        if name.ends_with(".xva") || name.ends_with(".xva.gz") {
            candidates.push(path);
        }
    }

    if candidates.is_empty() {
        bail!("No .xva or .xva.gz file found in {}", output_dir.display());
    }

    // FIX #5: was calling async_fs::metadata() inside a sync sort_by closure.
    //         Collect mtimes first (async), then sort synchronously on the results.
    let mut with_mtime: Vec<(PathBuf, Option<std::time::SystemTime>)> = Vec::new();
    for path in candidates {
        let mtime = async_fs::metadata(&path)
            .await
            .ok()
            .and_then(|m| m.modified().ok());
        with_mtime.push((path, mtime));
    }

    // Newest first
    with_mtime.sort_by(|(_, a), (_, b)| b.cmp(a));

    let (path, _) = with_mtime.into_iter().next().unwrap();
    info!("Selected XVA: {}", path.display());
    Ok(path)
}

// ── PHASE 9: Create release and upload ────────────────────────────────────────

fn generate_image_tag(head_sha: &str) -> String {
    let date = Utc::now().format("%Y%m%d");
    let short = &head_sha[..7.min(head_sha.len())];
    format!("{}{}-{}", IMAGE_TAG_PREFIX, date, short)
}

/// Does this release carry the published VM image for the given commits?
/// The tag encodes the xoa-hl short SHA (see generate_image_tag), the body
/// records the build-xoa-hl SHA it was built from (Vagrantin/xcp-hl#47), and
/// the XVA asset must be present, a release whose upload failed doesn't count.
fn is_image_release_for(release: &ReleaseInfo, short_sha: &str, build_xoa_hl_sha: &str) -> bool {
    !release.draft
        && release.tag_name.starts_with(IMAGE_TAG_PREFIX)
        && release.tag_name.ends_with(&format!("-{}", short_sha))
        && release
            .body
            .contains(&format!("(build-xoa-hl): {}", build_xoa_hl_sha))
        && release
            .assets
            .iter()
            .any(|a| a.name.ends_with(".xva") || a.name.ends_with(".xva.gz"))
}

/// Upload and API URLs of one release on `build-xoa-hl`.
#[derive(Debug, serde::Deserialize)]
struct ReleaseHandle {
    url: String,
    upload_url: String,
    html_url: String,
    assets_url: String,
    #[serde(default)]
    draft: bool,
    tag_name: String,
}

/// Create the image release as a draft, or reuse the one for this tag (idempotent).
///
/// A draft is invisible to anonymous readers (release-watch, Deploy XOA), so a
/// failed upload never leaves a published release without its XVA;
/// `publish_release` makes it public once the asset is in place.
///
/// The tag is created by the GitHub API on that repo's default branch. It
/// cannot be anchored to `target_sha`: that is an `xoa-hl` commit, which does
/// not exist here, the source commit is recorded in the tag suffix and the
/// release body instead. `build_xoa_hl_sha` (this repo's own HEAD) is
/// recorded in the body only, `is_image_release_for` matches on it.
async fn create_github_release(
    client: &GitHubClient,
    tag: &str,
    name: &str,
    target_sha: &str,
    build_xoa_hl_sha: &str,
) -> Result<ReleaseHandle> {
    // releases/tags/{tag} hides drafts, so look in the authenticated list.
    let list_url = format!(
        "https://api.github.com/repos/{}/releases?per_page=100",
        BUILD_XOA_HL_REPO
    );
    let releases: Vec<ReleaseHandle> = client
        .get(&list_url)
        .send()
        .await
        .context("Failed to list releases")?
        .error_for_status()
        .context("Failed to list releases")?
        .json()
        .await
        .context("Failed to parse the release list")?;
    if let Some(mut r) = releases.into_iter().find(|r| r.tag_name == tag) {
        info!(
            "Release {} already exists (draft: {}), reusing: {}",
            tag, r.draft, r.html_url
        );
        // Hide a release while replacing its image and provenance together.
        if !r.draft {
            r = client
                .patch(&r.url)
                .json(&release_patch(
                    &r.tag_name,
                    serde_json::json!({ "draft": true }),
                ))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
        }
        return Ok(r);
    }

    let create_url = format!(
        "https://api.github.com/repos/{}/releases",
        BUILD_XOA_HL_REPO
    );
    let payload = serde_json::json!({
        "tag_name":          tag,
        "name":              name,
        "body":              format!(
            "XOA HomeLab Edition VM image\nSource commit (xoa-hl): {}\nSource commit (build-xoa-hl): {}",
            target_sha, build_xoa_hl_sha
        ),
        "draft":             true,
        "prerelease":        false,
    });

    let res = client
        .post(&create_url)
        .json(&payload)
        .send()
        .await
        .context("Failed to POST GitHub Release")?;

    if !res.status().is_success() {
        let code = res.status();
        let body = res.text().await.unwrap_or_default();
        bail!("GitHub Release creation failed ({}): {}", code, body);
    }

    let release: ReleaseHandle = res
        .json()
        .await
        .context("Failed to parse GitHub Release response")?;

    info!("Created draft GitHub Release: {}", release.html_url);
    Ok(release)
}

/// Make a draft release public, once its XVA is uploaded. No-op if already public.
async fn publish_release(client: &GitHubClient, release: &ReleaseHandle) -> Result<String> {
    if !release.draft {
        return Ok(release.html_url.clone());
    }
    #[derive(serde::Deserialize)]
    struct Published {
        html_url: String,
        tag_name: String,
    }
    let published: Published = client
        .patch(&release.url)
        .json(&release_patch(
            &release.tag_name,
            serde_json::json!({ "draft": false, "make_latest": "true" }),
        ))
        .send()
        .await
        .context("Failed to publish the release")?
        .error_for_status()
        .context("Failed to publish the release")?
        .json()
        .await
        .context("Failed to parse the published release")?;
    if published.tag_name != release.tag_name {
        bail!(
            "release published as {} instead of {}",
            published.tag_name,
            release.tag_name
        );
    }
    info!("Published GitHub Release: {}", published.html_url);
    Ok(published.html_url)
}

/// Every release PATCH repeats tag_name: editing a draft without it leaves it untagged.
fn release_patch(tag: &str, mut fields: serde_json::Value) -> serde_json::Value {
    fields["tag_name"] = serde_json::Value::String(tag.to_string());
    fields
}

/// Waits before each upload attempt: a dropped connection or DNS outage gets about 20 minutes to clear.
const UPLOAD_RETRY_WAITS: [Duration; 4] = [
    Duration::from_secs(0),
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
];

#[derive(serde::Deserialize)]
struct Asset {
    id: u64,
    name: String,
    url: String,
    #[serde(default)]
    state: String,
}

/// The published URL must be independent of Packer's per-job VM/XVA name.
fn canonical_image_asset_name(path: &Path) -> Result<&'static str> {
    let name = path
        .file_name()
        .context("XVA path has no filename")?
        .to_string_lossy();
    if name.ends_with(".xva.gz") {
        Ok("XOA-hl.xva.gz")
    } else if name.ends_with(".xva") {
        Ok("XOA-hl.xva")
    } else {
        bail!("Unsupported XVA asset extension: {}", name)
    }
}

fn is_image_asset(name: &str) -> bool {
    name.ends_with(".xva") || name.ends_with(".xva.gz")
}

/// Uploads the XVA, retrying a failed attempt from scratch.
async fn upload_asset(
    client: &GitHubClient,
    upload_url: &str,
    assets_url: &str,
    xva_path: &Path,
) -> Result<()> {
    let mut last_err = None;
    for (attempt, wait) in UPLOAD_RETRY_WAITS.iter().enumerate() {
        if !wait.is_zero() {
            warn!(
                "Retrying the XVA upload in {}s (attempt {} of {})",
                wait.as_secs(),
                attempt + 1,
                UPLOAD_RETRY_WAITS.len()
            );
            sleep(*wait).await;
        }
        match upload_asset_once(client, upload_url, assets_url, xva_path).await {
            Ok(()) => {
                info!("XVA uploaded successfully");
                return Ok(());
            }
            Err(e) => {
                warn!("XVA upload attempt {} failed: {:#}", attempt + 1, e);
                last_err = Some(e);
            }
        }
    }
    Err(last_err.expect("at least one attempt")).context("XVA upload failed after every retry")
}

/// One upload attempt. If the release already holds a complete XVA (a forced rebuild), the new file
/// goes up under a temporary name, then replaces the old asset, so the download URL never breaks.
async fn upload_asset_once(
    client: &GitHubClient,
    upload_url: &str,
    assets_url: &str,
    xva_path: &Path,
) -> Result<()> {
    let file_size = async_fs::metadata(xva_path)
        .await
        .with_context(|| format!("Cannot stat {}", xva_path.display()))?
        .len();

    let file_name = canonical_image_asset_name(xva_path)?;

    info!(
        "Uploading {} ({:.2} GB)...",
        file_name,
        file_size as f64 / (1024.0_f64.powi(3))
    );

    let existing: Vec<Asset> = client
        .get(assets_url)
        .query(&[("per_page", "100")])
        .send()
        .await
        .context("Failed to list release assets")?
        .error_for_status()
        .context("Failed to list release assets")?
        .json()
        .await
        .context("Failed to parse release assets")?;
    let temp_name = format!("{}.new", file_name);
    // A partial upload ("starter") or a leftover temporary blocks its name; neither is a previous image.
    for stale in existing
        .iter()
        .filter(|a| a.name == temp_name || (a.name == file_name && a.state != "uploaded"))
    {
        client
            .delete(&stale.url)
            .send()
            .await?
            .error_for_status()
            .with_context(|| {
                format!("Failed to delete stale asset {} ({})", stale.name, stale.id)
            })?;
        info!(
            "Deleted stale asset {} ({}, state {})",
            stale.name, stale.id, stale.state
        );
    }
    let old = existing
        .iter()
        .find(|a| a.name == file_name && a.state == "uploaded");
    let upload_name = if old.is_some() {
        temp_name.as_str()
    } else {
        file_name
    };

    let file = async_fs::File::open(xva_path)
        .await
        .with_context(|| format!("Cannot open {}", xva_path.display()))?;
    let stream = tokio_util::io::ReaderStream::new(file);

    let res = client
        .post(format!("{}?name={}", upload_url, upload_name))
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", file_size)
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await
        .context("Upload request failed")?;

    if !res.status().is_success() {
        let code = res.status();
        let body = res.text().await.unwrap_or_default();
        bail!("GitHub asset upload failed ({}): {}", code, body);
    }

    let new: Asset = res
        .json()
        .await
        .context("Failed to parse the uploaded asset")?;
    if let Some(old) = old {
        client
            .delete(&old.url)
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("Failed to delete the previous {} ({})", old.name, old.id))?;
        client
            .patch(&new.url)
            .json(&serde_json::json!({ "name": file_name }))
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("Failed to rename {} to {}", new.name, file_name))?;
        info!(
            "Replaced the previous {} (asset {}) with asset {}",
            file_name, old.id, new.id
        );
    }
    // A previous build may have uploaded qa-xoa-build-N.xva or xoa-almalinux.xva.
    // Once the canonical asset is complete, remove every other image so XO Lite's
    // first-XVA selection cannot resolve an older build (#261).
    for stale in existing.iter().filter(|a| {
        a.state == "uploaded"
            && is_image_asset(&a.name)
            && a.id != new.id
            && old.map(|o| o.id) != Some(a.id)
    }) {
        client
            .delete(&stale.url)
            .send()
            .await?
            .error_for_status()
            .with_context(|| {
                format!(
                    "Failed to remove superseded XVA {} ({})",
                    stale.name, stale.id
                )
            })?;
        info!("Removed superseded XVA {} ({})", stale.name, stale.id);
    }
    Ok(())
}

// FIX #17: `type Result<T> = anyhow::Result<T>` that was at line 1002 has been
// removed entirely. `use anyhow::Result` at the top of the file already brings
// anyhow::Result into scope, the alias was redundant and confusing.

#[cfg(test)]
mod tests {
    #[test]
    fn release_patches_keep_the_tag() {
        let patch = super::release_patch("xoa-image-1", serde_json::json!({ "body": "b" }));
        assert_eq!(patch["tag_name"], "xoa-image-1");
        assert_eq!(patch["body"], "b");
    }

    use super::*;
    use shared::ReleaseAsset;

    #[test]
    fn published_asset_name_is_stable_across_build_vm_names() {
        assert_eq!(
            canonical_image_asset_name(Path::new("XOA-hl.xva")).unwrap(),
            "XOA-hl.xva"
        );
        assert_eq!(
            canonical_image_asset_name(Path::new("qa-xoa-build-36.xva")).unwrap(),
            "XOA-hl.xva"
        );
        assert_eq!(
            canonical_image_asset_name(Path::new("qa-xoa-build-37.xva")).unwrap(),
            "XOA-hl.xva"
        );
        assert_eq!(
            canonical_image_asset_name(Path::new("qa-xoa-build-38.xva.gz")).unwrap(),
            "XOA-hl.xva.gz"
        );
        assert!(canonical_image_asset_name(Path::new("qa-xoa-build-39.txt")).is_err());
    }

    fn release(tag: &str, asset_names: &[&str]) -> ReleaseInfo {
        release_with_body(tag, asset_names, "")
    }

    fn release_with_body(tag: &str, asset_names: &[&str], body: &str) -> ReleaseInfo {
        ReleaseInfo {
            tag_name: tag.to_string(),
            html_url: format!(
                "https://github.com/Vagrantin/build-xoa-hl/releases/tag/{}",
                tag
            ),
            assets: asset_names
                .iter()
                .map(|n| ReleaseAsset {
                    name: n.to_string(),
                    browser_download_url: format!("https://example.com/{}", n),
                })
                .collect(),
            body: body.to_string(),
            draft: false,
        }
    }

    #[test]
    fn image_release_requires_prefix_sha_build_sha_and_xva_asset() {
        let sha = "cb65556";
        let build_sha = "deadbeef";
        let body = format!("Source commit (build-xoa-hl): {}", build_sha);
        // The real thing: image tag for this SHA with an XVA asset and matching body
        assert!(is_image_release_for(
            &release_with_body("xoa-image-20260713-cb65556", &["xoa.xva.gz"], &body),
            sha,
            build_sha
        ));
        assert!(is_image_release_for(
            &release_with_body("xoa-image-20260713-cb65556", &["xoa.xva"], &body),
            sha,
            build_sha
        ));
        // RPM release at the same SHA is NOT an image
        assert!(!is_image_release_for(
            &release("v5.113.2_e281c536", &["xoa-hl-5.113.2.el9.noarch.rpm"]),
            sha,
            build_sha
        ));
        // Image release for a different commit
        assert!(!is_image_release_for(
            &release_with_body("xoa-image-20260701-090ce7e", &["xoa.xva.gz"], &body),
            sha,
            build_sha
        ));
        // Image release whose XVA upload failed (no asset) doesn't count
        assert!(!is_image_release_for(
            &release_with_body("xoa-image-20260713-cb65556", &[], &body),
            sha,
            build_sha
        ));
        assert!(!is_image_release_for(
            &release_with_body("xoa-image-20260713-cb65556", &["notes.txt"], &body),
            sha,
            build_sha
        ));
        // build-xoa-hl advanced since this release was built, no longer a match
        assert!(!is_image_release_for(
            &release_with_body("xoa-image-20260713-cb65556", &["xoa.xva.gz"], &body),
            sha,
            "newsha"
        ));
    }

    #[test]
    fn image_provenance_is_optional_for_legacy_but_strict_when_present() {
        assert_eq!(parse_image_rpm_tag("old image").unwrap(), None);
        assert_eq!(parse_image_rpm_tag("xoa-hl RPM tag: `v5.113.2_e281c536-ce47`\nxoa-hl RPM: `xoa-hl-5.113.2_e281c536-47.gca44911.xcpng8.3.el9.x86_64.rpm`").unwrap(), Some("v5.113.2_e281c536-ce47".into()));
        assert!(parse_image_rpm_tag("xoa-hl RPM tag: `v5.113.2_e281c536-ce47`").is_err());
        assert!(parse_image_rpm_tag("xoa-hl RPM tag: broken").is_err());
        assert!(parse_image_rpm_tag("xoa-hl RPM tag: `v1-ce1`\nxoa-hl RPM tag: `v1-ce2`").is_err());
        // The image pin is serialized independently of the mutable RPM state.
        let mut state = XoaHlVersionState {
            image_rpm_tag: "v1-ce1".into(),
            ..Default::default()
        };
        state.rpm.last_tag = "v1-ce2".into();
        let restored: XoaHlVersionState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored.image_rpm_tag, "v1-ce1");
        assert_eq!(restored.rpm.last_tag, "v1-ce2");
    }

    #[test]
    fn running_workflow_is_not_an_outcome() {
        assert_eq!(workflow_outcome("In Progress"), None);
    }

    #[test]
    fn every_finished_conclusion_is_an_outcome() {
        assert_eq!(workflow_outcome("success"), Some(WorkflowOutcome::Success));
        for c in ["failure", "cancelled", "skipped", "timed_out"] {
            assert_eq!(
                workflow_outcome(c),
                Some(WorkflowOutcome::Ended(c.to_string()))
            );
        }
    }

    #[test]
    fn fallback_only_when_xoa_hl_is_unchanged() {
        assert!(may_fall_back_to_last_rpm(true));
        assert!(!may_fall_back_to_last_rpm(false));
    }

    #[test]
    fn fallback_rpm_is_newest_ce_release_with_an_rpm() {
        let releases = vec![
            release("xoa-image-20260713-cb65556", &["xoa.xva.gz"]),
            release("v5.114.0_aaaaaaaa-ce2", &[]),
            release("v5.113.2_e281c536-ce7", &["xoa-hl-7.noarch.rpm"]),
            release("v5.113.2_e281c536-ce6", &["xoa-hl-6.noarch.rpm"]),
        ];
        let picked = newest_rpm_release(&releases).expect("a release carries an RPM");
        assert_eq!(picked.tag_name, "v5.113.2_e281c536-ce7");
        assert!(newest_rpm_release(&releases[..2]).is_none());
    }

    #[test]
    fn generated_image_tag_matches_its_own_release_check() {
        let sha = "cb65556aabbccdd";
        let build_sha = "deadbeef";
        let tag = generate_image_tag(sha);
        let body = format!("Source commit (build-xoa-hl): {}", build_sha);
        assert!(is_image_release_for(
            &release_with_body(&tag, &["xoa.xva.gz"], &body),
            &sha[..7],
            build_sha
        ));
    }

    #[test]
    fn newest_ce_release_ignores_legacy_tags() {
        let version = "5.113.2_e281c536";
        let releases = vec![
            release("xoa-image-20260713-cb65556", &["xoa.xva.gz"]),
            release("v5.113.2_e281c536", &["xoa-hl-5.113.2.el9.noarch.rpm"]),
            release(
                "v5.113.2_e281c536-ce7",
                &["xoa-hl-5.113.2_e281c536-7.noarch.rpm"],
            ),
            release(
                "v5.113.2_e281c536-ce3",
                &["xoa-hl-5.113.2_e281c536-3.noarch.rpm"],
            ),
            // A ce release of a different upstream pin must not match either.
            release(
                "v5.114.0_aabbccdd-ce9",
                &["xoa-hl-5.114.0_aabbccdd-9.noarch.rpm"],
            ),
        ];
        let (found, counter) = newest_ce_release(&releases, version).expect("ce release found");
        assert_eq!(found.tag_name, "v5.113.2_e281c536-ce7");
        assert_eq!(counter, 7);
    }

    #[test]
    fn newest_ce_release_returns_none_when_only_legacy_tags_exist() {
        let releases = vec![
            release("xoa-image-20260713-cb65556", &["xoa.xva.gz"]),
            release("v5.113.2_e281c536", &["xoa-hl-5.113.2.el9.noarch.rpm"]),
        ];
        assert!(newest_ce_release(&releases, "5.113.2_e281c536").is_none());
    }

    #[test]
    fn counter_resets_on_version_change_and_increments_otherwise() {
        let state = ComponentVersionState {
            upstream_version: "5.113.2_e281c536".to_string(),
            ce_counter: 6,
            last_tag: "v5.113.2_e281c536-ce6".to_string(),
            last_built_sha: "cb65556".to_string(),
        };
        // Same version: one past the local counter.
        assert_eq!(next_ce_counter(&state, "5.113.2_e281c536", None), 7);
        // New upstream pin: the counter restarts.
        assert_eq!(next_ce_counter(&state, "5.114.0_aabbccdd", None), 1);
        // Lost state: the published releases decide.
        assert_eq!(
            next_ce_counter(
                &ComponentVersionState::default(),
                "5.113.2_e281c536",
                Some(7)
            ),
            8
        );
        // Stale state behind the releases: the releases win.
        assert_eq!(next_ce_counter(&state, "5.113.2_e281c536", Some(9)), 10);
    }

    #[test]
    fn rpm_asset_url_picks_the_rpm() {
        assert_eq!(
            rpm_asset_url(&release(
                "v5.113.2_e281c536-ce7",
                &["notes.txt", "xoa-hl.noarch.rpm"]
            )),
            Some("https://example.com/xoa-hl.noarch.rpm".to_string())
        );
        assert_eq!(rpm_asset_url(&release("v5.113.2_e281c536-ce7", &[])), None);
        assert_eq!(
            rpm_asset_url(&release("xoa-image-20260713-cb65556", &["xoa.xva.gz"])),
            None
        );
    }

    /// A state file written before the image_* rename must still load: load()
    /// falls back to Default on a parse error, silently dropping the rpm state
    /// and re-cutting a ce release that already exists.
    #[test]
    fn pre_rename_state_file_still_loads() {
        let old = r#"{
            "last_built_sha": "cb65556aabb",
            "last_tag": "xoa-image-20260713-cb65556",
            "last_built_at": "2026-07-13T00:00:00Z",
            "rpm": {
                "upstream_version": "5.113.2_e281c536",
                "ce_counter": 6,
                "last_tag": "v5.113.2_e281c536-ce6",
                "last_built_sha": "cb65556aabb"
            }
        }"#;
        let state: XoaHlVersionState = serde_json::from_str(old).expect("old state must parse");
        assert_eq!(state.image_xoa_hl_sha, "cb65556aabb");
        assert_eq!(state.image_tag, "xoa-image-20260713-cb65556");
        // build-xoa-hl was not tracked back then, so it stays empty and forces
        // one rebuild rather than wrongly skipping.
        assert_eq!(state.image_build_xoa_hl_sha, "");
        // The rpm sub-state is what a silent reset would have thrown away.
        assert_eq!(state.rpm.ce_counter, 6);
        assert_eq!(state.rpm.last_tag, "v5.113.2_e281c536-ce6");
    }

    #[test]
    fn build_config_overlays_known_keys() {
        let mut config = BuildConfig::default();
        apply_build_config(
            &mut config,
            r#"
# XCP-ng Hypervisor Connection
XCPNG_IP="192.168.7.42"
XCPNG_USER=admin
SR_NAME='NVMe storage'
SR_ISO_NAME="NFS ISOs"
VM_NETWORK_NAME="LAN"

VM_DISK_SIZE_MB=20000
VM_MEMORY_MB="4096"
"#,
        )
        .unwrap();
        assert_eq!(config.xcpng_ip, "192.168.7.42");
        assert_eq!(config.xcpng_user, "admin");
        assert_eq!(config.sr_name, "NVMe storage");
        assert_eq!(config.sr_iso_name, "NFS ISOs");
        assert_eq!(config.vm_network_name, "LAN");
        assert_eq!(config.vm_disk_size_mb, 20000);
        assert_eq!(config.vm_memory_mb, 4096);
        // Untouched keys keep their defaults
        assert_eq!(config.vm_name, "XOA-hl");
    }

    #[test]
    fn build_config_empty_file_keeps_defaults() {
        let mut config = BuildConfig::default();
        apply_build_config(&mut config, "\n# comments only\n").unwrap();
        assert_eq!(config.xcpng_ip, BuildConfig::default().xcpng_ip);
    }

    #[test]
    fn build_config_unknown_key_is_ignored() {
        let mut config = BuildConfig::default();
        apply_build_config(
            &mut config,
            "DEBIAN_ISO_URL=\"http://example.com\"\nVM_NAME=xoa\n",
        )
        .unwrap();
        assert_eq!(config.vm_name, "xoa");
    }

    #[test]
    fn shipped_sample_parses_and_matches_defaults() {
        let mut config = BuildConfig::default();
        apply_build_config(&mut config, include_str!("../build.config.sample")).unwrap();
        let d = BuildConfig::default();
        assert_eq!(config.xcpng_ip, d.xcpng_ip);
        assert_eq!(config.xcpng_user, d.xcpng_user);
        assert_eq!(config.sr_name, d.sr_name);
        assert_eq!(config.sr_iso_name, d.sr_iso_name);
        assert_eq!(config.vm_network_name, d.vm_network_name);
        assert_eq!(config.vm_name, d.vm_name);
        assert_eq!(config.vm_disk_size_mb, d.vm_disk_size_mb);
        assert_eq!(config.vm_memory_mb, d.vm_memory_mb);
        assert_eq!(config.min_free_disk_gb, d.min_free_disk_gb);
        assert_eq!(config.almalinux_iso_url, d.almalinux_iso_url);
        assert_eq!(config.xe_guest_utilities_url, d.xe_guest_utilities_url);
        assert_eq!(
            config.xe_guest_utilities_xenstore_url,
            d.xe_guest_utilities_xenstore_url
        );
    }

    #[test]
    fn df_available_is_read_in_bytes() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                  /dev/mapper/vg-root 73334784 52936692 20398108 73% /\n";
        assert_eq!(parse_df_available(df).unwrap(), 20_398_108 * 1024);
    }

    #[test]
    fn unreadable_df_output_is_an_error_not_a_pass() {
        assert!(parse_df_available("").is_err());
        assert!(parse_df_available("Filesystem 1024-blocks\n").is_err());
        assert!(parse_df_available("h\n/dev/x 1 2 - 3% /\n").is_err());
    }

    #[test]
    fn free_space_boundary_and_message() {
        assert!(require_free_space(20 * GIB, 20).is_ok());
        assert!(require_free_space(20 * GIB - 1, 20).is_err());
        // The free space that failed build/xoa-vm-agent #93.
        let msg = require_free_space(20_888_662_016, 20)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("required 20GB, have 19.4GB"), "{msg}");
        // Never prints the minimum as the failing value.
        let msg = require_free_space(20 * GIB - 1, 20)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("have 19.9GB"), "{msg}");
    }

    #[test]
    fn disk_is_checked_before_the_rpm_tag() {
        let source = include_str!("main.rs");
        let body = &source[source.find("async fn main()").unwrap()..];
        let check = body.find("check_disk_space(").unwrap();
        let tag = body.find("create_and_push_tag(").unwrap();
        assert!(check < tag, "a run without room must not push a tag");
    }

    #[test]
    fn missing_build_directory_falls_back_to_its_parent() {
        let dir = std::env::temp_dir();
        assert_eq!(existing_ancestor(&dir.join("no-such-dir/a/b")), dir);
        assert_eq!(existing_ancestor(&dir), dir);
    }

    #[test]
    fn build_config_min_free_disk_overrides_default() {
        let mut config = BuildConfig::default();
        assert_eq!(config.min_free_disk_gb, DEFAULT_MIN_FREE_DISK_GB);
        apply_build_config(&mut config, "MIN_FREE_DISK_GB=20\n").unwrap();
        assert_eq!(config.min_free_disk_gb, 20);
        assert!(apply_build_config(&mut config, "MIN_FREE_DISK_GB=-1\n").is_err());
    }

    #[test]
    fn build_config_load_from_missing_path_uses_defaults() {
        let config = BuildConfig::load_from("/nonexistent/xoa-build.config").unwrap();
        assert_eq!(config.xcpng_ip, BuildConfig::default().xcpng_ip);
    }

    #[test]
    fn exported_vm_label_and_disk_payload_regressions() {
        let status = std::process::Command::new("python3")
            .arg("-I")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/test_normalize_xva.py"
            ))
            .status()
            .expect("python3 is required by the image builder");
        assert!(status.success());
    }

    #[test]
    fn packer_template_keeps_vm_for_the_agent_to_remove() {
        let json: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&BuildConfig::default())).unwrap();
        assert_eq!(json["builders"][0]["keep_vm"], "always");
    }

    #[tokio::test]
    async fn provisioning_files_are_required_and_finalization_is_last() {
        let json: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&BuildConfig::default())).unwrap();
        let steps = json["provisioners"].as_array().unwrap();
        assert_eq!(
            steps.last().unwrap()["inline"][0],
            "bash /root/xoa-finalize-state.sh"
        );
        let root = std::env::temp_dir().join(format!("provisioning-test-{}", std::process::id()));
        let repo = root.join("repo");
        let output = root.join("build");
        for step in steps.iter().filter(|s| s["type"] == "file") {
            let path = repo.join(step["source"].as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fixture").unwrap();
        }
        copy_provisioning_files(&repo, &output).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(output.join("scripts/xoa-apply-credentials.mjs")).unwrap(),
            "fixture"
        );
        std::fs::remove_file(repo.join("scripts/xoa-apply-credentials.mjs")).unwrap();
        let error = copy_provisioning_files(&repo, &output).await.unwrap_err();
        assert!(error.to_string().contains("xoa-apply-credentials.mjs"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn packer_template_stamps_the_release_after_the_rpm() {
        let config = BuildConfig {
            xoa_hl_tag: "v5.113.2_e281c536-ce38".to_string(),
            ..Default::default()
        };
        let json: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        let steps = json["provisioners"].as_array().unwrap();
        let inline = |s: &serde_json::Value| s["inline"].to_string();
        let rpm = steps
            .iter()
            .position(|s| inline(s).contains("xoa-hl.rpm"))
            .unwrap();
        let stamp = inline(&steps[rpm + 1]);
        assert!(stamp.contains("> /etc/xoa-hl-vm-release"));
        assert!(stamp.contains("release v5.113.2_e281c536-ce38"));
    }

    #[test]
    fn release_stamp_command_writes_the_about_page_line() {
        // A fake rpm stands in for the image's; the file goes to a temp dir.
        let dir = std::env::temp_dir().join(format!("stamp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = release_stamp_command("v5.113.2_e281c536-ce38").replace(
            "/etc/xoa-hl-vm-release",
            &dir.join("out").display().to_string(),
        );
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "rpm() {{ echo 38.g5f33c81.xcpng8.3.el9; }}; {script}"
            ))
            .status()
            .unwrap();
        assert!(out.success());
        let line = std::fs::read_to_string(dir.join("out")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(line.starts_with("built 20"), "{line}");
        assert!(
            line.ends_with(", commit 5f33c81, release v5.113.2_e281c536-ce38\n"),
            "{line}"
        );
    }

    #[test]
    fn awkward_passwords_survive_template_and_kickstart() {
        let config = BuildConfig {
            almalinux_root_password: r#"a#b'c"d\e f"#.to_string(),
            xcpng_password: r#"x"y\z"#.to_string(),
            ..Default::default()
        };
        let json: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert_eq!(
            json["builders"][0]["ssh_password"],
            config.almalinux_root_password.as_str()
        );
        assert_eq!(
            json["builders"][0]["remote_password"],
            config.xcpng_password.as_str()
        );

        let ks = generate_kickstart(&config).unwrap();
        let line = ks.lines().find(|l| l.starts_with("rootpw ")).unwrap();
        let hash = line.rsplit(' ').next().unwrap();
        assert!(line.starts_with("rootpw --iscrypted --allow-ssh $6$"));
        assert!(!ks.contains(&config.almalinux_root_password));
        assert!(sha_crypt::sha512_check(&config.almalinux_root_password, hash).is_ok());
    }

    #[test]
    fn iso_vdi_name_changes_with_the_checksum() {
        let a = iso_vdi_name(ALMALINUX_ISO_URL, "sha256:7762a4b45a66235726db");
        assert_eq!(a, "AlmaLinux-9-latest-x86_64-minimal-7762a4b45a66.iso");
        assert_ne!(
            a,
            iso_vdi_name(ALMALINUX_ISO_URL, "sha256:0123456789abcdef")
        );
        assert_eq!(
            iso_vdi_name("https://h/x/a.iso?checksum=x", "sha256:ab"),
            "a-ab.iso"
        );
    }

    #[test]
    fn packer_template_names_the_iso_disk_only_when_reused() {
        let mut config = BuildConfig {
            almalinux_iso_checksum: "sha256:7762a4b45a66235726db".to_string(),
            ..Default::default()
        };
        let upload: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert!(upload["builders"][0].get("iso_name").is_none());
        assert_eq!(upload["builders"][0]["iso_url"], ALMALINUX_ISO_URL);

        config.reuse_iso_vdi = true;
        let reuse: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert_eq!(
            reuse["builders"][0]["iso_name"],
            "AlmaLinux-9-latest-x86_64-minimal-7762a4b45a66.iso"
        );
    }

    #[test]
    fn only_older_detached_uploads_are_stale() {
        let stem = "AlmaLinux-9-latest-x86_64-minimal";
        let current = "AlmaLinux-9-latest-x86_64-minimal-7762a4b45a66.iso";
        let rec = |name: &str, temp: bool, vbds: &[&str]| {
            serde_json::json!({
                "name_label": name,
                "other_config": if temp { serde_json::json!({"temp": "temp"}) } else { serde_json::json!({}) },
                "VBDs": vbds,
            })
        };
        // Older checksum and the pre-checksum name, detached: stale.
        assert!(is_stale_iso_upload(
            &rec(
                "AlmaLinux-9-latest-x86_64-minimal-0123456789ab.iso",
                true,
                &[]
            ),
            stem,
            current
        ));
        assert!(is_stale_iso_upload(
            &rec("AlmaLinux-9-latest-x86_64-minimal.iso", true, &[]),
            stem,
            current
        ));
        // Current ISO, a kept failed build's attached ISO, a user's own disk, another image: kept.
        assert!(!is_stale_iso_upload(
            &rec(current, true, &[]),
            stem,
            current
        ));
        assert!(!is_stale_iso_upload(
            &rec(
                "AlmaLinux-9-latest-x86_64-minimal-0123456789ab.iso",
                true,
                &["OpaqueRef:1"]
            ),
            stem,
            current
        ));
        assert!(!is_stale_iso_upload(
            &rec("AlmaLinux-9-latest-x86_64-minimal.iso", false, &[]),
            stem,
            current
        ));
        assert!(!is_stale_iso_upload(
            &rec("Rocky-9-minimal.iso", true, &[]),
            stem,
            current
        ));
    }

    #[test]
    fn created_instance_uuid_is_read_through_colour_codes() {
        let line = "\x1b[1;32m==> xenserver-iso: Created instance '0b5c7d1e-2f3a-4b6c-8d9e-0f1a2b3c4d5e'\x1b[0m\n";
        assert_eq!(
            parse_created_instance(line).as_deref(),
            Some("0b5c7d1e-2f3a-4b6c-8d9e-0f1a2b3c4d5e")
        );
        assert_eq!(
            parse_created_instance("==> xenserver-iso: Destroying VM"),
            None
        );
        assert_eq!(
            parse_created_instance("Created instance 'not-a-uuid'"),
            None
        );
    }

    #[test]
    fn vnc_race_is_recognised_and_survives_anyhow() {
        // The line from build/xoa-vm-agent #35 (2026-10-12).
        let line = "\x1b[1;31m==> xenserver-iso: Error establishing VNC session: error parsing ProtocolVersion.\x1b[0m\n";
        assert!(line.contains(PACKER_VNC_RACE));
        let e: anyhow::Error = PackerVncRace {
            vm: Some("77aed780-6354-75f1-6a02-9d15086da443".into()),
        }
        .into();
        let race = e.downcast_ref::<PackerVncRace>().expect("typed error kept");
        assert_eq!(
            race.vm.as_deref(),
            Some("77aed780-6354-75f1-6a02-9d15086da443")
        );
        assert!(anyhow::anyhow!("Packer build failed (exit code: Some(1))")
            .downcast_ref::<PackerVncRace>()
            .is_none());
    }

    #[test]
    fn build_config_rejects_garbage() {
        let mut config = BuildConfig::default();
        assert!(apply_build_config(&mut config, "not a key value line\n").is_err());
        assert!(apply_build_config(&mut config, "VM_MEMORY_MB=lots\n").is_err());
    }

    /// SR and PBD records shaped like the Dev host's JSON-RPC replies (2026-12-22).
    fn host_records(
        library_attached: bool,
        library_used: i64,
    ) -> (serde_json::Value, serde_json::Value) {
        let srs = serde_json::json!({
            "OpaqueRef:local": {"name_label": "Local storage", "type": "ext",
                "physical_size": 437908725760_i64, "physical_utilisation": 105851158528_i64,
                "PBDs": ["OpaqueRef:pbd-local"]},
            "OpaqueRef:tools": {"name_label": "XCP-ng Tools", "type": "iso",
                "physical_size": -1, "physical_utilisation": -1, "PBDs": ["OpaqueRef:pbd-tools"]},
            "OpaqueRef:lib": {"name_label": DEFAULT_ISO_SR_NAME, "type": "iso",
                "physical_size": 20957446144_i64, "physical_utilisation": library_used,
                "PBDs": ["OpaqueRef:pbd-lib"], "other_config": {"xcp-hl-managed": "iso-store"}},
        });
        let pbds = serde_json::json!({
            "OpaqueRef:pbd-local": {"currently_attached": true},
            "OpaqueRef:pbd-tools": {"currently_attached": true},
            "OpaqueRef:pbd-lib": {"currently_attached": library_attached,
                "host": "OpaqueRef:host",
                "device_config": {"location": ISO_LIBRARY_DIR, "legacy_mode": "true"}},
        });
        (srs, pbds)
    }

    /// lsblk.py list_block_devices reply, shaped like the Dev host's (2026-12-22).
    fn lsblk(library_mounted: bool) -> String {
        let lib = if library_mounted { ISO_LIBRARY_DIR } else { "" };
        serde_json::json!({"blockdevices": [
            {"kname": "sr0", "mountpoint": "", "type": "rom"},
            {"kname": "sda", "mountpoint": "", "type": "disk", "children": [
                {"kname": "sda1", "mountpoint": "/", "type": "part"},
                {"kname": "sda7", "mountpoint": lib, "type": "part"}]}]})
        .to_string()
    }

    #[test]
    fn built_in_library_is_mount_checked_other_iso_srs_are_not() {
        let (mut srs, mut pbds) = host_records(true, 0);
        assert_eq!(
            library_mount(&srs["OpaqueRef:lib"], &pbds),
            Some(("OpaqueRef:host".into(), ISO_LIBRARY_DIR.into()))
        );
        srs["OpaqueRef:lib"]["other_config"] = serde_json::json!({});
        pbds["OpaqueRef:pbd-lib"]["device_config"]["location"] = "/srv/isos".into();
        assert_eq!(library_mount(&srs["OpaqueRef:lib"], &pbds), None);
        let (srs, pbds) = host_records(false, 0);
        assert_eq!(library_mount(&srs["OpaqueRef:lib"], &pbds), None);
    }

    #[test]
    fn unmounted_library_is_an_error_with_the_fix() {
        let mounted = mountpoints(&lsblk(true)).unwrap();
        assert!(
            mounted.contains(&ISO_LIBRARY_DIR.to_string()),
            "{mounted:?}"
        );
        require_mounted(DEFAULT_ISO_SR_NAME, ISO_LIBRARY_DIR, &mounted).unwrap();
        let unmounted = mountpoints(&lsblk(false)).unwrap();
        assert_eq!(unmounted, vec!["/".to_string()]);
        let e = require_mounted(DEFAULT_ISO_SR_NAME, ISO_LIBRARY_DIR, &unmounted)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("no partition is mounted on /var/opt/xen/xcp-hl-iso"),
            "{e}"
        );
        assert!(e.contains("`mount /var/opt/xen/xcp-hl-iso`"), "{e}");
        assert!(mountpoints("not json").is_err());
    }

    #[test]
    fn library_path_with_a_trailing_slash_is_the_same_directory() {
        let (srs, mut pbds) = host_records(true, 0);
        pbds["OpaqueRef:pbd-lib"]["device_config"]["location"] =
            format!("{}/", ISO_LIBRARY_DIR).into();
        let (_, dir) = library_mount(&srs["OpaqueRef:lib"], &pbds).unwrap();
        assert_eq!(dir, ISO_LIBRARY_DIR);
        let slash = vec![format!("{}/", ISO_LIBRARY_DIR)];
        require_mounted(DEFAULT_ISO_SR_NAME, ISO_LIBRARY_DIR, &slash).unwrap();
        require_mounted(DEFAULT_ISO_SR_NAME, &slash[0], &[ISO_LIBRARY_DIR.into()]).unwrap();
        assert_eq!(trim_dir("/"), "/");
        assert_eq!(trim_dir("//"), "/");
    }

    #[test]
    fn lsblk_mountpoints_array_is_read_and_unknown_formats_are_errors() {
        let newer = serde_json::json!({"blockdevices": [
            {"kname": "sda", "mountpoints": [null], "children": [
                {"kname": "sda1", "mountpoints": ["/"]},
                {"kname": "sda7", "mountpoints": [ISO_LIBRARY_DIR, "/mnt/other"]}]}]})
        .to_string();
        let mut found = mountpoints(&newer).unwrap();
        found.sort();
        assert_eq!(found, vec!["/", "/mnt/other", ISO_LIBRARY_DIR]);
        // No mountpoint field at all: the caller warns instead of stopping the build.
        let unknown = r#"{"blockdevices": [{"kname": "sda", "children": [{"kname": "sda7"}]}]}"#;
        assert!(mountpoints(unknown).is_err());
        assert!(mountpoints(r#"{"blockdevices": []}"#).is_err());
    }

    #[test]
    fn iso_library_is_the_default_upload_sr() {
        let d = BuildConfig::default();
        assert_eq!(d.sr_iso_name, "XCP-HL ISO library");
        assert_eq!(d.sr_name, "Local storage");
        let mut config = BuildConfig::default();
        apply_build_config(&mut config, "SR_ISO_NAME=\n").unwrap();
        assert_eq!(config.sr_iso_name, "");
    }

    #[test]
    fn attached_iso_library_is_chosen_with_its_free_space() {
        let (srs, pbds) = host_records(true, 2121728);
        let target = find_iso_library(&srs, &pbds, DEFAULT_ISO_SR_NAME, "Local storage").unwrap();
        assert_eq!(
            target,
            IsoTarget::Library {
                sr: "OpaqueRef:lib".into(),
                free: Some(20957446144 - 2121728)
            }
        );
    }

    #[test]
    fn missing_iso_library_falls_back_to_sr_name() {
        let (srs, pbds) = host_records(true, 0);
        let srs = serde_json::json!({"OpaqueRef:local": srs["OpaqueRef:local"].clone()});
        assert_eq!(
            find_iso_library(&srs, &pbds, DEFAULT_ISO_SR_NAME, "Local storage").unwrap(),
            IsoTarget::Fallback
        );
        // A name that matches nothing is "missing" too; an empty name opts out.
        let (srs, pbds) = host_records(true, 0);
        assert_eq!(
            find_iso_library(&srs, &pbds, "Other ISO SR", "Local storage").unwrap(),
            IsoTarget::Fallback
        );
        assert_eq!(
            find_iso_library(&srs, &pbds, "", "Local storage").unwrap(),
            IsoTarget::Fallback
        );
    }

    #[test]
    fn unattached_iso_library_is_an_error_not_a_fallback() {
        let (srs, pbds) = host_records(false, 0);
        let e = find_iso_library(&srs, &pbds, DEFAULT_ISO_SR_NAME, "Local storage")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("\"XCP-HL ISO library\" exists but is not attached"),
            "{e}"
        );
        assert!(e.contains("does not fall back to \"Local storage\""), "{e}");
        assert!(e.contains("xe pbd-plug"), "{e}");
    }

    #[test]
    fn duplicate_iso_sr_names_are_an_error() {
        let (mut srs, pbds) = host_records(true, 0);
        srs["OpaqueRef:lib2"] = srs["OpaqueRef:lib"].clone();
        let e = find_iso_library(&srs, &pbds, DEFAULT_ISO_SR_NAME, "Local storage").unwrap_err();
        assert!(e.to_string().contains("2 SRs are named"), "{e}");
    }

    #[test]
    fn unknown_sr_size_reads_as_unknown_free_space() {
        let (srs, _) = host_records(true, 0);
        assert_eq!(sr_free_bytes(&srs["OpaqueRef:tools"]), None);
        assert_eq!(sr_free_bytes(&srs["OpaqueRef:lib"]), Some(20957446144));
    }

    #[test]
    fn full_iso_library_fails_with_sizes_and_how_to_free_space() {
        let iso = 2985295872; // AlmaLinux-9-latest-x86_64-minimal.iso on 2026-12-22
        let free = 2 * GIB;
        let e = require_iso_room(DEFAULT_ISO_SR_NAME, Some(free), Some(iso))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("SR \"XCP-HL ISO library\" has 2.0 GB free"),
            "{e}"
        );
        assert!(e.contains("the ISO needs 2.8 GB (2985295872 bytes)"), "{e}");
        assert!(e.contains("xe vdi-destroy uuid=<uuid>"), "{e}");
        assert!(e.contains("/var/opt/xen/xcp-hl-iso"), "{e}");
        assert!(e.contains("does not fall back"), "{e}");
        // Exactly enough room passes; so does an unknown size on either side.
        assert!(require_iso_room(DEFAULT_ISO_SR_NAME, Some(iso), Some(iso)).is_ok());
        assert!(require_iso_room(DEFAULT_ISO_SR_NAME, None, Some(iso)).is_ok());
        assert!(require_iso_room(DEFAULT_ISO_SR_NAME, Some(free), None).is_ok());
    }

    #[test]
    fn packer_template_names_the_upload_sr() {
        let mut config = BuildConfig {
            almalinux_iso_checksum: "sha256:7762a4b45a66235726db".to_string(),
            iso_upload_sr: DEFAULT_ISO_SR_NAME.to_string(),
            ..Default::default()
        };
        let t: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert_eq!(t["builders"][0]["sr_iso_name"], "XCP-HL ISO library");
        assert_eq!(t["builders"][0]["sr_name"], "Local storage");

        // Unresolved never reaches the plugin as "", which means the pool default SR.
        config.iso_upload_sr = String::new();
        let t: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert_eq!(t["builders"][0]["sr_iso_name"], "Local storage");

        config.iso_upload_sr = "ISO \"quoted\" SR".to_string();
        let t: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        assert_eq!(t["builders"][0]["sr_iso_name"], "ISO \"quoted\" SR");
    }

    #[test]
    fn iso_sr_check_stops_the_build_before_packer() {
        let source = include_str!("main.rs");
        let body = &source[source.find("async fn main()").unwrap()..];
        let check = body.find("prepare_iso_vdi(&mut config)").unwrap();
        assert!(body[check..].find("ISO SR check failed").unwrap() < 400);
        assert!(check < body.find("generate_build_files(&build_dir").unwrap());
    }

    /// Live check against a real host: XAPI_URL=https://<host>/jsonrpc XAPI_SESSION_FILE=<file>.
    #[tokio::test]
    #[ignore]
    async fn live_iso_library_on_a_real_host() {
        let (client, url, s) = live_session();
        let mut config = BuildConfig::default();
        let IsoTarget::Library { free, .. } = resolve_iso_target(&client, &url, &s, &config)
            .await
            .unwrap()
        else {
            panic!("the host has no attached {DEFAULT_ISO_SR_NAME:?}");
        };
        let free = free.expect("the library reports its size");
        println!("library free: {free} bytes");
        let iso = iso_download_size(ALMALINUX_ISO_URL)
            .await
            .expect("mirror gives a size");
        println!("AlmaLinux ISO: {iso} bytes");
        assert!(require_iso_room(DEFAULT_ISO_SR_NAME, Some(free), Some(iso)).is_ok());
        let full = require_iso_room(DEFAULT_ISO_SR_NAME, Some(free), Some(free + 1)).unwrap_err();
        println!("full library: {full}");

        config.sr_iso_name = "XCP-HL ISO library (absent, live test)".into();
        let missing = resolve_iso_target(&client, &url, &s, &config)
            .await
            .unwrap();
        assert_eq!(missing, IsoTarget::Fallback);
        println!(
            "missing library: {missing:?}, upload goes to {:?}",
            config.sr_name
        );
    }

    /// XAPI_URL and XAPI_SESSION_FILE (an open session) for the ignored live tests.
    fn live_session() -> (reqwest::Client, String, String) {
        let url = std::env::var("XAPI_URL").expect("XAPI_URL");
        let file = std::env::var("XAPI_SESSION_FILE").expect("XAPI_SESSION_FILE");
        let s = std::fs::read_to_string(file).unwrap().trim().to_string();
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        (client, url, s)
    }

    /// Runs the production ISO SR step and prints its outcome; the validation list checks it per host state.
    /// Like a build, it also removes older detached AlmaLinux uploads on that host.
    #[tokio::test]
    #[ignore]
    async fn live_prepare_iso_vdi() {
        let (client, url, s) = live_session();
        let mut config = BuildConfig {
            xcpng_ip: url.clone(),
            // A checksum no disk carries, so nothing is reused or renamed.
            almalinux_iso_checksum: format!("sha256:{}", "0".repeat(64)),
            ..Default::default()
        };
        if let Ok(name) = std::env::var("LIVE_SR_ISO_NAME") {
            config.sr_iso_name = name;
        }
        match prepare_iso_vdi_in(&client, &url, &s, &mut config).await {
            Ok(()) => println!(
                "OUTCOME ok upload_sr={:?} reuse={}",
                config.iso_upload_sr, config.reuse_iso_vdi
            ),
            Err(e) => println!("OUTCOME error {e:#}"),
        }
        let t: serde_json::Value =
            serde_json::from_str(&generate_packer_template(&config)).unwrap();
        println!("TEMPLATE sr_iso_name={}", t["builders"][0]["sr_iso_name"]);
    }

    /// In the library: an older detached upload is removed, the checksum-named disk is reused.
    #[tokio::test]
    #[ignore]
    async fn live_iso_housekeeping_in_library() {
        let (client, url, s) = live_session();
        let mut config = BuildConfig {
            // A unique stem, so no real upload on the host is ever matched.
            almalinux_iso_url: "https://example.invalid/isolib-livetest-20261222.iso".into(),
            almalinux_iso_checksum: format!("sha256:{}", "ab".repeat(32)),
            ..Default::default()
        };
        let IsoTarget::Library { sr, .. } = resolve_iso_target(&client, &url, &s, &config)
            .await
            .unwrap()
        else {
            panic!("no attached {DEFAULT_ISO_SR_NAME:?}");
        };
        let current = iso_vdi_name(&config.almalinux_iso_url, &config.almalinux_iso_checksum);
        let create = |name: String| {
            serde_json::json!([s, {
                "name_label": name, "name_description": "isolib live test, delete today",
                "SR": sr, "virtual_size": "1048576", "type": "user", "sharable": false,
                "read_only": false, "other_config": {"temp": "temp"},
                "xenstore_data": {}, "sm_config": {}, "tags": []
            }])
        };
        let stale = xapi_call(
            &client,
            &url,
            "VDI.create",
            create("isolib-livetest-20261222-000000000000.iso".into()),
        )
        .await
        .unwrap();
        let kept = xapi_call(&client, &url, "VDI.create", create(current.clone()))
            .await
            .unwrap();

        find_reusable_iso(&client, &url, &s, &mut config)
            .await
            .unwrap();
        let stale_gone = xapi_call(&client, &url, "VDI.get_uuid", serde_json::json!([s, stale]))
            .await
            .is_err();
        println!(
            "stale upload removed: {stale_gone}, reuse of {current:?}: {}",
            config.reuse_iso_vdi
        );
        xapi_call(&client, &url, "VDI.destroy", serde_json::json!([s, kept]))
            .await
            .unwrap();
        assert!(
            stale_gone,
            "the older detached upload in the library was kept"
        );
        assert!(
            config.reuse_iso_vdi,
            "the checksum-named disk in the library was not reused"
        );
    }
}
