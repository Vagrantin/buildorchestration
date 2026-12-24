# XCP-orchestrator

## Overview

XCP-orchestrator holds the build agents for XCP-HL components. They run as
Jenkins jobs on the Jenkins host (`jenkins-infra`: `docs/iso-agent.md`,
`docs/xoa-vm-agent.md`), nightly at 19:00 UTC:

* **`iso-agent`**: checks `xolite-ce` and `xoa-proxy` for upstream changes, dispatches and monitors their GitHub Actions builds, then builds and tags `xcp-ng-ce-iso`.
* **`xoa-vm-agent`**: checks `xoa-hl` and `build-xoa-hl` for changes, pushes the `v{version}-ce{N}` tag that starts xoa-hl's RPM release, waits for it, then runs Packer against the Test XCP-ng host to build and publish the XOA VM (XVA) image.
* **`shared`**: GitHub API client, version-state and status types used by both agents.

Status, history and manual runs are Jenkins' own: the build console and
history, and "Build with Parameters" (`FORCE`) on each job.

## Key Features

* Version and state management: each agent persists its version-state JSON under `/var/lib/xcp-hl-orchestrator/` (bind-mounted from the Jenkins host and backed up nightly), so a rebuild only fires when what it depends on has moved.
* GitHub integration: tags and dispatches the component workflows and follows them to a published release.

## Secrets and configuration

The agents read `GITHUB_TOKEN`, and for `xoa-vm-agent` also
`XCPNG_PASSWORD` and `ALMALINUX_ROOT_PASSWORD`, from the environment, where
Jenkins' `with-secrets` puts the values resolved from the vault. An
unresolved `pass://` reference is rejected. `xoa-vm-agent` reads its build
config from the path in `XOA_BUILD_CONFIG` (the job renders it per run).
They still accept systemd credentials (`CREDENTIALS_DIRECTORY`), but no
systemd deployment is shipped any more (xcp-hl#77).

### Where `xoa-vm-agent` uploads the ISO

Before Packer runs, the agent reads the build host's SRs over XAPI and sets the
plugin's `sr_iso_name` (the SR that receives the AlmaLinux ISO upload):

| On the build host | Result |
|---|---|
| The `SR_ISO_NAME` SR exists, is attached and has room for the ISO | The ISO goes there. Default: `XCP-HL ISO library` (`/var/opt/xen/xcp-hl-iso`, 20 GB) |
| No SR has that name (an older host) | The ISO goes to `SR_NAME` (`Local storage`), with a warning in the log |
| The SR exists but has less free space than the ISO | The build stops with the free space, the ISO size and how to free space |
| The SR exists but is not attached (PBD unplugged), or the name is used twice | The build stops; plug the PBD or rename the SR |
| The built-in library is attached but its partition is not mounted on `/var/opt/xen/xcp-hl-iso` | The build stops: the upload would fill the dom0 root filesystem. Mount it and run `xe sr-scan` |

The ISO size comes from a `HEAD` request on the ISO URL, and the SR's free space
is read after an `SR.scan`. When either is unknown, the size check is skipped
with a warning. `SR_ISO_NAME=""` sends the ISO to `SR_NAME`. When a disk with the
checksum name already exists on any SR, it is reused and nothing is uploaded.
The VM disks always go to `SR_NAME`.

The mount check uses the stock XCP-ng `lsblk.py` XAPI plugin on the SR's host. It
applies to the built-in library only (`other_config xcp-hl-managed=iso-store`, or
the directory `/var/opt/xen/xcp-hl-iso`). On a host without the plugin, or when
its reply has no mountpoint field, it is skipped with a warning.

## Releases

Binaries come from `xcp-orchestrator-v*` releases built by
`.github/workflows/xcp-orchestrator.yml` (static x86_64 musl). Jenkins' agent
image pins one release by version and sha256 (`jenkins-infra/agent/Dockerfile`).

## History

Until 2026-09-28 the agents ran on a dedicated orchestrator VM from systemd
timers, with an `orchestrator` aggregator (dashboard `build_report.html` and
Ollama diagnostics of failed runs) and an `orchestrator-api` trigger service
on port 8787. Both were retired with that VM in xcp-hl#77; they remain in git
history.

## Tech Stack

* Language: Rust (Edition 2021)
* Runtime: Tokio (Async I/O)
* Serialization: Serde (JSON and data modeling)
* Networking: Reqwest (HTTP communication)
* Logging: Tracing (Structured logging and telemetry)
* Error Handling: Anyhow and Thiserror
