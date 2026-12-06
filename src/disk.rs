//! Disk usage overview and cleanup ("prune") over the Docker Engine API.
//!
//! The data source is the same one `docker system df` uses: `GET
//! /system/df`. Since Engine API v1.52 the daemon answers it with a
//! per-category usage summary (totals, active counts, reclaimable bytes)
//! alongside the per-object items; older daemons return only the legacy
//! item arrays, which the typed [`SystemDataUsageResponse`] does not
//! model — so for those the snapshot falls back to the list endpoints
//! (`/images/json`, `/volumes`, `/containers/json`) and computes the
//! summaries itself. On that path sizes and reclaimable figures are sums
//! over the object lists (shared image layers count more than once) and
//! the build cache is not reported at all; [`DiskSnapshot::note`] says
//! so, and the UI shows it.
//!
//! Networks are the exception on both paths: df never mentions them, so
//! their summary comes from `GET /networks` plus the container list (the
//! network's own container list is never populated), with the prunability
//! rules the daemon's prune itself applies — see [`networks_usage`].
//!
//! The cleanup half maps the prune operations the Docker CLI exposes —
//! `docker container prune`, `docker image prune [-a]`, `docker volume
//! prune -a`, `docker network prune`, `docker builder prune -a` — onto
//! their Engine API equivalents and turns the daemon's report into a
//! small payload the UI can toast. Two sweeps carry the `-a` (`all`)
//! flag on purpose, because the page's reclaimable figure counts every
//! unused object while the plain prune would reclaim a fraction of it:
//! a BuildKit daemon's default build-cache prune removes only records
//! that are neither shared nor internal/frontend — typically nothing at
//! all, since most records are shared between builds — and a default
//! volume prune removes only anonymous volumes, never the named ones.

use std::collections::{HashMap, HashSet};

use bollard::errors::Error;
use bollard::models::{ContainerSummaryStateEnum, Network, SystemDataUsageResponse};
use bollard::query_parameters::{
    ListContainersOptionsBuilder, ListImagesOptions, ListNetworksOptions, ListVolumesOptions,
    PruneBuildOptionsBuilder, PruneContainersOptions, PruneImagesOptionsBuilder,
    PruneNetworksOptions, PruneVolumesOptionsBuilder,
};
use serde::{Deserialize, Serialize};

use crate::engine::Engine;

/* ---------- snapshot types (the API contract with the web client) ---------- */

/// Usage summary for one object category — the row `docker system df`
/// prints for it.
#[derive(Debug, Clone, Serialize)]
pub struct CategoryUsage {
    pub total_count: i64,
    /// Objects currently in use (images: referenced by a container;
    /// containers: running; volumes: referenced by a container; build
    /// cache: in use). `None` when the daemon reports nothing.
    pub active_count: Option<i64>,
    /// Bytes in use. `None` when nothing reported a size (or the daemon
    /// does not compute category sizes at all).
    pub total_size: Option<u64>,
    /// Bytes a prune of this category would reclaim, per the daemon's own
    /// arithmetic (shared layers counted once). `None` when unknown.
    pub reclaimable: Option<u64>,
}

impl CategoryUsage {
    fn empty() -> Self {
        Self {
            total_count: 0,
            active_count: None,
            total_size: None,
            reclaimable: None,
        }
    }
}

/// One container row: everything the list needs to show it and to say
/// whether `docker container prune` would remove it.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerRow {
    /// Short container id (12 hex chars).
    pub id: String,
    pub name: String,
    pub image: String,
    /// Docker state verbatim (`running`, `exited`, `created`, ...).
    pub state: String,
    pub status: String,
    /// Creation time, seconds since the UNIX epoch.
    pub created: Option<i64>,
    /// Writable-layer size in bytes — what removing the container frees.
    /// `None` when the daemon did not report one (running containers
    /// usually have none).
    pub size_rw: Option<u64>,
    /// Compose project / service from the container's labels, when present.
    pub project: Option<String>,
    pub service: Option<String>,
    /// True when `docker container prune` would remove it: stopped, dead,
    /// or created-but-never-started. Running and paused containers are
    /// never prunable (prune skips both).
    pub prunable: bool,
}

/// One image row. `dangling` is what `docker image prune` removes (no
/// tags); `unused` (no container references it) is the wider sweep
/// `docker image prune -a` removes.
#[derive(Debug, Clone, Serialize)]
pub struct ImageRow {
    /// Short image id (`sha256:` prefix stripped, 12 hex chars).
    pub id: String,
    /// Repo tags; empty for a dangling image.
    pub tags: Vec<String>,
    /// Creation time, seconds since the UNIX epoch.
    pub created: Option<i64>,
    /// Total size including shared layers.
    pub size: Option<u64>,
    /// Size shared with other images; `None` when not computed.
    pub shared_size: Option<u64>,
    /// Number of containers (any state) using this image; `None` when the
    /// daemon did not compute it.
    pub containers: Option<i64>,
    pub dangling: bool,
    /// `Some(true)` when no container uses the image; `None` when unknown.
    pub unused: Option<bool>,
    /// Compose project label, when present (build images carry it).
    pub project: Option<String>,
    /// Dangling or known-unused — i.e. some image prune would remove it.
    pub prunable: bool,
}

/// One volume row. `ref_count` is the number of containers referencing
/// the volume; `None` when neither the daemon nor the container mount
/// lists could say.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeRow {
    pub name: String,
    pub driver: String,
    pub mountpoint: Option<String>,
    /// Creation time as the daemon reported it (RFC 3339 string).
    pub created_at: Option<String>,
    /// Bytes used (local driver only; `None` otherwise or when unknown).
    pub size: Option<u64>,
    pub ref_count: Option<i64>,
    /// Compose project / volume name from the volume's labels.
    pub project: Option<String>,
    pub volume: Option<String>,
    /// `Some(true)` when no container references it and the daemon's
    /// prune would remove it — local driver, no mount options, data and
    /// all. `None` when the reference count is unknown.
    pub prunable: Option<bool>,
}

/// One build-cache record (`docker builder prune` territory).
#[derive(Debug, Clone, Serialize)]
pub struct BuildCacheRow {
    pub id: String,
    pub description: String,
    pub size: Option<u64>,
    pub in_use: bool,
    pub shared: bool,
    /// RFC 3339 strings as the daemon reported them.
    pub created_at: Option<String>,
    pub last_used_at: Option<String>,
    pub usage_count: Option<i64>,
    /// Not in use — what `docker builder prune` removes.
    pub prunable: bool,
}

/// One network row. Networks occupy no disk, so the row carries no size:
/// `in_use` says whether a live container is attached, `prunable` says
/// whether `docker network prune` would remove the network.
#[derive(Debug, Clone, Serialize)]
pub struct NetworkRow {
    /// Short network id (12 hex chars).
    pub id: String,
    pub name: String,
    pub driver: String,
    /// Creation time as the daemon reported it (RFC 3339 string).
    pub created: Option<String>,
    /// Compose project label, when present.
    pub project: Option<String>,
    /// A container with a live sandbox is attached. Stopped and created
    /// containers don't hold endpoints — the daemon's prune removes
    /// networks their containers reference.
    pub in_use: bool,
    /// `docker network prune` would remove it: not one of the built-in
    /// bridge/host/none networks, no live container attached, and not a
    /// config-only or swarm-ingress network.
    pub prunable: bool,
}

/// The whole disk page in one payload: the five category summaries plus
/// the per-object rows behind them.
#[derive(Debug, Serialize)]
pub struct DiskSnapshot {
    /// Milliseconds since the UNIX epoch when the snapshot was taken.
    pub fetched_ms: u64,
    /// Which path produced the data: `"df"` — the daemon reported usage
    /// summaries (Engine API >= 1.52); `"lists"` — computed from the list
    /// endpoints because the daemon is too old to report summaries.
    pub source: &'static str,
    /// Caveat for the user; only set on the `"lists"` path.
    pub note: Option<String>,
    pub images: CategoryUsage,
    pub containers: CategoryUsage,
    pub volumes: CategoryUsage,
    pub build_cache: CategoryUsage,
    /// Networks carry no sizes — the summary counts objects only (both
    /// size fields are always `None` here).
    pub networks: CategoryUsage,
    pub containers_list: Vec<ContainerRow>,
    pub images_list: Vec<ImageRow>,
    pub volumes_list: Vec<VolumeRow>,
    pub build_cache_list: Vec<BuildCacheRow>,
    pub networks_list: Vec<NetworkRow>,
}

/* ---------- snapshot: the df path (modern daemons) ---------- */

/// One df item, deserialized from the `serde_json::Value` the stubs hand
/// over in the `*Usage.Items` arrays. Everything is optional: the shape
/// has drifted between daemon versions, and a missing field must degrade
/// to "unknown", not to a parse failure that sinks the whole snapshot.
#[derive(Deserialize)]
struct DfImage {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "RepoTags", default)]
    repo_tags: Option<Vec<String>>,
    #[serde(rename = "Created", default)]
    created: Option<i64>,
    #[serde(rename = "Size", default)]
    size: Option<i64>,
    #[serde(rename = "SharedSize", default)]
    shared_size: Option<i64>,
    #[serde(rename = "Containers", default)]
    containers: Option<i64>,
    // Option, not a bare map: the daemon sends an explicit `null` for
    // label-less objects, and `default` only covers missing fields.
    #[serde(rename = "Labels", default)]
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct DfContainer {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "Names", default)]
    names: Option<Vec<String>>,
    #[serde(rename = "Image", default)]
    image: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<String>,
    #[serde(rename = "Status", default)]
    status: Option<String>,
    #[serde(rename = "Created", default)]
    created: Option<i64>,
    #[serde(rename = "SizeRw", default)]
    size_rw: Option<i64>,
    #[serde(rename = "Labels", default)]
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct DfUsageData {
    #[serde(rename = "Size", default)]
    size: Option<i64>,
    #[serde(rename = "RefCount", default)]
    ref_count: Option<i64>,
}

#[derive(Deserialize)]
struct DfVolume {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Driver", default)]
    driver: Option<String>,
    #[serde(rename = "Mountpoint", default)]
    mountpoint: Option<String>,
    #[serde(rename = "CreatedAt", default)]
    created_at: Option<String>,
    // Option, not a bare map: the daemon sends an explicit `null` for
    // label-less objects, and `default` only covers missing fields.
    #[serde(rename = "Labels", default)]
    labels: Option<HashMap<String, String>>,
    #[serde(rename = "UsageData", default)]
    usage_data: Option<DfUsageData>,
}

#[derive(Deserialize)]
struct DfCache {
    // The build-cache items spell the id "ID" (not "Id") — as reported
    // by daemons down to 1.24.
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(rename = "Description", default)]
    description: Option<String>,
    #[serde(rename = "InUse", default)]
    in_use: Option<bool>,
    #[serde(rename = "Shared", default)]
    shared: Option<bool>,
    #[serde(rename = "Size", default)]
    size: Option<i64>,
    #[serde(rename = "CreatedAt", default)]
    created_at: Option<String>,
    #[serde(rename = "LastUsedAt", default)]
    last_used_at: Option<String>,
    #[serde(rename = "UsageCount", default)]
    usage_count: Option<i64>,
}

/// Build the snapshot from a df response that carries usage summaries.
fn from_df(df: &SystemDataUsageResponse) -> DiskSnapshot {
    let (images, images_list) = match &df.image_usage {
        Some(u) => {
            let rows: Vec<ImageRow> = u
                .items
                .iter()
                .flatten()
                .filter_map(|v| serde_json::from_value::<DfImage>(v.clone()).ok())
                .map(|i| {
                    image_row(
                        &i.id,
                        i.repo_tags.as_deref().unwrap_or(&[]),
                        i.created,
                        pos(i.size),
                        pos(i.shared_size),
                        nonneg(i.containers),
                        label(i.labels.as_ref(), "com.docker.compose.project").map(str::to_string),
                    )
                })
                .collect();
            // The daemon omits zero-valued summary fields (Go's
            // omitempty), so an absent figure means 0 — the same 0
            // `docker system df` prints — not "unknown".
            let usage = CategoryUsage {
                total_count: u.total_count.unwrap_or(0),
                active_count: u.active_count.or(Some(0)),
                total_size: pos(u.total_size).or(Some(0)),
                // Note: Engine 29.0–29.3.x over-reports this figure — it
                // counted in-use images as reclaimable (moby#51775, fixed
                // in 29.4.1). Passed through anyway: dockrs doesn't track
                // the daemon's version, and the prune itself is safe —
                // only the displayed number can be off. Caveat is
                // documented in the README.
                reclaimable: pos(u.reclaimable).or(Some(0)),
            };
            (usage, rows)
        }
        None => (CategoryUsage::empty(), Vec::new()),
    };

    let (containers, containers_list) = match &df.container_usage {
        Some(u) => {
            let rows: Vec<ContainerRow> = u
                .items
                .iter()
                .flatten()
                .filter_map(|v| serde_json::from_value::<DfContainer>(v.clone()).ok())
                .map(|c| {
                    container_row(
                        &c.id,
                        c.names.as_ref().and_then(|n| n.first()),
                        c.image.as_deref().unwrap_or(""),
                        c.state.as_deref().unwrap_or("unknown"),
                        c.status.as_deref().unwrap_or(""),
                        c.created,
                        pos(c.size_rw),
                        c.labels.as_ref(),
                    )
                })
                .collect();
            // The daemon omits zero-valued figures, so absent ones mean
            // 0; the items' writable-layer sizes are a cross-check for
            // daemons that omit the summary while carrying item sizes
            // (rw layers are not shared, so the sum is exact — and it
            // is what the daemon's own container figures add up to).
            let item_total: u64 = rows.iter().filter_map(|r| r.size_rw).sum();
            let item_reclaimable: u64 = rows
                .iter()
                .filter(|r| r.prunable)
                .filter_map(|r| r.size_rw)
                .sum();
            let usage = CategoryUsage {
                total_count: u.total_count.unwrap_or(0),
                active_count: u.active_count.or(Some(0)),
                total_size: pos(u.total_size).or(Some(item_total)),
                reclaimable: pos(u.reclaimable).or(Some(item_reclaimable)),
            };
            (usage, rows)
        }
        None => (CategoryUsage::empty(), Vec::new()),
    };

    let (volumes, volumes_list) = match &df.volume_usage {
        Some(u) => {
            let rows: Vec<VolumeRow> = u
                .items
                .iter()
                .flatten()
                .filter_map(|v| serde_json::from_value::<DfVolume>(v.clone()).ok())
                .map(|v| {
                    let usage = v.usage_data;
                    volume_row(
                        &v.name,
                        v.driver.as_deref().unwrap_or(""),
                        v.mountpoint.as_deref(),
                        v.created_at,
                        usage.as_ref().and_then(|d| pos(d.size)),
                        usage.as_ref().and_then(|d| nonneg(d.ref_count)),
                        v.labels.as_ref(),
                    )
                })
                .collect();
            // Absent figures mean 0 (the daemon omits zeros). The
            // reclaimable figure is exactly what the page's volume sweep
            // removes: the df items are already filtered to the local,
            // option-free volumes the daemon's prune acts on.
            let usage = CategoryUsage {
                total_count: u.total_count.unwrap_or(0),
                active_count: u.active_count.or(Some(0)),
                total_size: pos(u.total_size).or(Some(0)),
                reclaimable: pos(u.reclaimable).or(Some(0)),
            };
            (usage, rows)
        }
        None => (CategoryUsage::empty(), Vec::new()),
    };

    let (build_cache, build_cache_list) = match &df.build_cache_usage {
        Some(u) => {
            let rows: Vec<BuildCacheRow> = u
                .items
                .iter()
                .flatten()
                .filter_map(|v| serde_json::from_value::<DfCache>(v.clone()).ok())
                .map(|c| cache_row(&c))
                .collect();
            // The daemon's own Reclaimable figure undercounts what the
            // page's sweep actually frees: it skips shared records, while
            // `builder prune -a` (what the button sends) removes them
            // too. So sum the records a prune would remove — an estimate
            // (shared layers between records count more than once), but
            // exactly the set the reclaim acts on. An empty `{}` summary
            // is an empty cache: a known 0, not "unknown".
            let usage = CategoryUsage {
                total_count: u.total_count.unwrap_or(0),
                active_count: Some(rows.iter().filter(|r| r.in_use).count() as i64),
                total_size: pos(u.total_size).or(Some(rows.iter().filter_map(|r| r.size).sum())),
                reclaimable: Some(
                    rows.iter()
                        .filter(|r| r.prunable)
                        .map(|r| r.size.unwrap_or(0))
                        .sum(),
                ),
            };
            (usage, rows)
        }
        None => (CategoryUsage::empty(), Vec::new()),
    };

    DiskSnapshot {
        fetched_ms: now_ms(),
        source: "df",
        note: None,
        images,
        containers,
        volumes,
        build_cache,
        // df never mentions networks; snapshot() fills these in from
        // the list endpoints.
        networks: CategoryUsage::empty(),
        containers_list,
        images_list,
        volumes_list,
        build_cache_list,
        networks_list: Vec::new(),
    }
}

/* ---------- snapshot: the lists path (older daemons) ---------- */

/// The caveat the `"lists"` path carries: on a daemon without usage
/// summaries, sizes and reclaimable figures are sums over the object
/// lists (shared image layers count more than once) and the build cache
/// is not reported at all.
const LISTS_NOTE: &str = "This Docker daemon does not report disk-usage summaries (Engine API < 1.52) — sizes and reclaimable figures are summed from the object lists and may double-count shared layers; the build cache is not reported.";

/// Build the snapshot from the list endpoints, for daemons whose df
/// response carries no usage summaries (Engine API < 1.52).
async fn from_lists(engine: &Engine) -> Result<DiskSnapshot, Error> {
    let docker = engine.docker();
    let images = docker.list_images(None::<ListImagesOptions>).await?;
    let volumes = docker
        .list_volumes(None::<ListVolumesOptions>)
        .await?
        .volumes
        .unwrap_or_default();
    let containers = docker
        .list_containers(Some(
            // `size` makes the daemon report each container's writable
            // layer — the only size source this path has for containers.
            ListContainersOptionsBuilder::default()
                .all(true)
                .size(true)
                .build(),
        ))
        .await?;

    // GET /volumes never populates UsageData, but every container's
    // mount list does: count the containers (any state) referencing
    // each volume — that count is exactly what the daemon's reference
    // count is.
    let mut mount_counts: HashMap<&str, i64> = HashMap::new();
    for c in &containers {
        for m in c.mounts.iter().flatten() {
            if m.typ.as_deref() == Some("volume")
                && let Some(name) = m.name.as_deref()
            {
                *mount_counts.entry(name).or_insert(0) += 1;
            }
        }
    }

    let images_list: Vec<ImageRow> = images
        .iter()
        .map(|i| {
            image_row(
                &i.id,
                &i.repo_tags,
                Some(i.created),
                pos(Some(i.size)),
                pos(Some(i.shared_size)),
                nonneg(Some(i.containers)),
                label(Some(&i.labels), "com.docker.compose.project").map(str::to_string),
            )
        })
        .collect();
    let containers_list: Vec<ContainerRow> = containers
        .iter()
        .map(|c| {
            container_row(
                c.id.as_deref().unwrap_or(""),
                c.names.as_ref().and_then(|n| n.first()),
                c.image.as_deref().unwrap_or(""),
                state_str(&c.state),
                c.status.as_deref().unwrap_or(""),
                c.created,
                pos(c.size_rw),
                c.labels.as_ref(),
            )
        })
        .collect();
    let volumes_list: Vec<VolumeRow> = volumes
        .iter()
        .map(|v| {
            let usage = v.usage_data.as_ref();
            // The daemon's usage data wins; failing that (or when it says
            // "not available" with -1) the mount count stands in — and a
            // volume no container mounts has a reference count of zero,
            // so its absence from the mount map is a known 0, not unknown.
            let ref_count = usage
                .and_then(|d| nonneg(Some(d.ref_count)))
                .or_else(|| mount_counts.get(v.name.as_str()).copied().or(Some(0)));
            let mut row = volume_row(
                &v.name,
                &v.driver,
                Some(v.mountpoint.as_str()),
                v.created_at.as_ref().map(|d| d.to_string()),
                usage.and_then(|d| pos(Some(d.size))),
                ref_count,
                Some(&v.labels),
            );
            // The daemon's prune never removes non-local volumes or ones
            // with mount options — even with `all` — so don't claim them
            // as prunable. (The df path needs no such check: its items
            // are already filtered to the prune-eligible set.)
            if v.driver != "local" || !v.options.is_empty() {
                row.prunable = Some(false);
            }
            row
        })
        .collect();

    // Sums over the lists — the best arithmetic available without the
    // daemon's own (see LISTS_NOTE). The lists are complete, so a
    // category with no prunable rows has a known reclaimable of 0, not
    // "unknown".
    let images = CategoryUsage {
        total_count: images_list.len() as i64,
        active_count: Some(
            images_list
                .iter()
                .filter(|r| r.containers.is_some_and(|c| c > 0))
                .count() as i64,
        ),
        total_size: sum_known(images_list.iter().map(|r| r.size)),
        reclaimable: reclaimable_of(
            images_list.iter().filter(|r| r.prunable).map(|r| r.size),
            images_list.iter().any(|r| r.prunable),
        ),
    };
    let containers = CategoryUsage {
        total_count: containers_list.len() as i64,
        active_count: Some(
            containers_list
                .iter()
                .filter(|r| r.state == "running")
                .count() as i64,
        ),
        total_size: sum_known(containers_list.iter().map(|r| r.size_rw)),
        reclaimable: reclaimable_of(
            containers_list
                .iter()
                .filter(|r| r.prunable)
                .map(|r| r.size_rw),
            containers_list.iter().any(|r| r.prunable),
        ),
    };
    let volumes = CategoryUsage {
        total_count: volumes_list.len() as i64,
        active_count: Some(
            volumes_list
                .iter()
                .filter(|r| r.ref_count.is_some_and(|c| c > 0))
                .count() as i64,
        ),
        total_size: sum_known(volumes_list.iter().map(|r| r.size)),
        reclaimable: reclaimable_of(
            volumes_list
                .iter()
                .filter(|r| r.prunable == Some(true))
                .map(|r| r.size),
            volumes_list.iter().any(|r| r.prunable == Some(true)),
        ),
    };

    Ok(DiskSnapshot {
        fetched_ms: now_ms(),
        source: "lists",
        note: Some(LISTS_NOTE.to_string()),
        images,
        containers,
        volumes,
        build_cache: CategoryUsage::empty(),
        networks: CategoryUsage::empty(),
        containers_list,
        images_list,
        volumes_list,
        build_cache_list: Vec::new(),
        networks_list: Vec::new(),
    })
}

/* ---------- networks (both paths) ---------- */

/// The networks summary, which df never reports: `GET /networks` for the
/// networks themselves — its per-network container list is never
/// populated — plus the container list for the attachments.
///
/// "In use" means a container with a live sandbox is attached: stopped
/// and created containers hold no endpoints, and the daemon's prune
/// removes networks they reference (verified against the daemon: it
/// walks the networks, skips the predefined and config-only ones, and
/// removes every network left without an endpoint).
async fn networks_usage(engine: &Engine) -> Result<(CategoryUsage, Vec<NetworkRow>), Error> {
    let docker = engine.docker();
    let nets = docker.list_networks(None::<ListNetworksOptions>).await?;
    let ctrs = docker
        .list_containers(Some(
            ListContainersOptionsBuilder::default().all(true).build(),
        ))
        .await?;
    let mut attached: HashSet<String> = HashSet::new();
    for c in &ctrs {
        let live = matches!(
            c.state,
            Some(
                ContainerSummaryStateEnum::RUNNING
                    | ContainerSummaryStateEnum::PAUSED
                    | ContainerSummaryStateEnum::RESTARTING
                    | ContainerSummaryStateEnum::STOPPING
            )
        );
        if !live {
            continue;
        }
        if let Some(networks) = c
            .network_settings
            .as_ref()
            .and_then(|s| s.networks.as_ref())
        {
            attached.extend(networks.keys().cloned());
        }
    }
    let rows: Vec<NetworkRow> = nets.iter().map(|n| network_row(n, &attached)).collect();
    let usage = CategoryUsage {
        total_count: rows.len() as i64,
        active_count: Some(rows.iter().filter(|r| r.in_use).count() as i64),
        // Networks occupy no disk — the daemon reports no sizes for them,
        // and a prune reclaims none.
        total_size: None,
        reclaimable: None,
    };
    Ok((usage, rows))
}

/// One network row from the daemon's list entry and the set of network
/// names a live container is attached to.
fn network_row(n: &Network, attached: &HashSet<String>) -> NetworkRow {
    let name = n.name.clone().unwrap_or_default();
    // The daemon's own definition of prunable (libnetwork): not one of
    // the built-in networks, not a config-only placeholder, and no
    // endpoints left. The ingress mesh and config-only networks never
    // qualify either — the daemon's prune walks around both.
    let built_in = matches!(name.as_str(), "bridge" | "host" | "none");
    let in_use = attached.contains(&name);
    let prunable =
        !built_in && !in_use && !n.config_only.unwrap_or(false) && !n.ingress.unwrap_or(false);
    NetworkRow {
        id: short_id(n.id.as_deref().unwrap_or("")),
        name,
        driver: n.driver.clone().unwrap_or_default(),
        created: n.created.clone(),
        project: label(n.labels.as_ref(), "com.docker.compose.project").map(str::to_string),
        in_use,
        prunable,
    }
}

/* ---------- shared row builders ---------- */

/// One image row from whatever shape the two paths hand over. The
/// prunable flags follow the CLI's own rules: dangling (no tags) is what
/// `docker image prune` removes; "unused" (no container references it,
/// only known when the daemon computed the count) is the wider
/// `docker image prune -a` sweep.
fn image_row(
    id: &str,
    tags: &[String],
    created: Option<i64>,
    size: Option<u64>,
    shared_size: Option<u64>,
    containers: Option<i64>,
    project: Option<String>,
) -> ImageRow {
    let dangling = tags.is_empty() || tags.iter().all(|t| t.is_empty());
    let unused = containers.map(|c| c == 0);
    ImageRow {
        id: short_id(id),
        tags: tags.to_vec(),
        created,
        size,
        shared_size,
        containers,
        dangling,
        unused,
        project,
        prunable: dangling || unused == Some(true),
    }
}

/// One container row. Prunable means "a `docker container prune` would
/// remove it": stopped, dead, or created-but-never-started. Running and
/// paused containers are skipped by the daemon's prune, so they are not
/// claimed here either.
// Eight distinct fields, mapped from two different daemon shapes (the df
// items and the container summaries) with no natural grouping to fold them
// into — the row constructor takes them directly.
#[allow(clippy::too_many_arguments)]
fn container_row(
    id: &str,
    name: Option<&String>,
    image: &str,
    state: &str,
    status: &str,
    created: Option<i64>,
    size_rw: Option<u64>,
    labels: Option<&HashMap<String, String>>,
) -> ContainerRow {
    ContainerRow {
        id: short_id(id),
        name: name
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_default(),
        image: image.to_string(),
        state: state.to_string(),
        status: status.to_string(),
        created,
        size_rw,
        project: label(labels, "com.docker.compose.project").map(str::to_string),
        service: label(labels, "com.docker.compose.service").map(str::to_string),
        prunable: matches!(state, "exited" | "created" | "dead"),
    }
}

/// One volume row. `prunable` is `Some(true)` exactly when the daemon's
/// volume prune (with `all`, which is what the page's sweep sends) would
/// remove the volume — unreferenced, local, no mount options — data and
/// all; `None` keeps the UI honest when nothing could say.
fn volume_row(
    name: &str,
    driver: &str,
    mountpoint: Option<&str>,
    created_at: Option<String>,
    size: Option<u64>,
    ref_count: Option<i64>,
    labels: Option<&HashMap<String, String>>,
) -> VolumeRow {
    VolumeRow {
        name: name.to_string(),
        driver: driver.to_string(),
        mountpoint: mountpoint.map(str::to_string),
        created_at,
        size,
        ref_count,
        project: label(labels, "com.docker.compose.project").map(str::to_string),
        volume: label(labels, "com.docker.compose.volume").map(str::to_string),
        prunable: ref_count.map(|r| r == 0),
    }
}

fn cache_row(c: &DfCache) -> BuildCacheRow {
    BuildCacheRow {
        id: short_id(&c.id),
        description: c.description.clone().unwrap_or_default(),
        size: pos(c.size),
        in_use: c.in_use.unwrap_or(false),
        shared: c.shared.unwrap_or(false),
        created_at: c.created_at.clone(),
        last_used_at: c.last_used_at.clone(),
        usage_count: c.usage_count,
        prunable: !c.in_use.unwrap_or(false),
    }
}

/* ---------- small helpers ---------- */

/// Non-negative ints become `Some`; `-1` is the daemon's "not computed"
/// sentinel and becomes `None`.
fn nonneg(v: Option<i64>) -> Option<i64> {
    v.filter(|&x| x >= 0)
}

/// Non-negative byte counts become `Some`; negatives (the daemons'
/// "not available") become `None`.
fn pos(v: Option<i64>) -> Option<u64> {
    v.filter(|&x| x >= 0).map(|x| x as u64)
}

/// Sum of the known values, or `None` when nothing was known (so the UI
/// can tell "0 bytes" from "not reported").
fn sum_known<I: IntoIterator<Item = Option<u64>>>(iter: I) -> Option<u64> {
    let mut sum: Option<u64> = None;
    for v in iter.into_iter().flatten() {
        sum = Some(sum.unwrap_or(0) + v);
    }
    sum
}

/// Reclaimable bytes over the sizes of the rows a prune would remove: a
/// known `Some(0)` when nothing qualifies (the lists are complete, so an
/// empty selection really reclaims nothing), the sum of the known sizes
/// otherwise, and `None` only when a qualifying row's size is unknown.
fn reclaimable_of<I: Iterator<Item = Option<u64>>>(sizes: I, any_qualifies: bool) -> Option<u64> {
    if any_qualifies {
        sum_known(sizes)
    } else {
        Some(0)
    }
}

/// A compose label's value, treating the empty string as absent.
fn label<'a>(labels: Option<&'a HashMap<String, String>>, key: &str) -> Option<&'a str> {
    labels
        .and_then(|m| m.get(key))
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
}

/// Docker's long hex ids down to the 12 chars `docker ps` shows, and the
/// `sha256:` prefix off image ids.
fn short_id(id: &str) -> String {
    let id = id.trim_start_matches("sha256:");
    id.chars().take(12).collect()
}

/// The raw state string of a typed container summary (the lists path has
/// no df item to read it from).
fn state_str(state: &Option<ContainerSummaryStateEnum>) -> &'static str {
    match state {
        Some(ContainerSummaryStateEnum::CREATED) => "created",
        Some(ContainerSummaryStateEnum::RUNNING) => "running",
        Some(ContainerSummaryStateEnum::PAUSED) => "paused",
        Some(ContainerSummaryStateEnum::RESTARTING) => "restarting",
        Some(ContainerSummaryStateEnum::EXITED) => "exited",
        Some(ContainerSummaryStateEnum::REMOVING) => "removing",
        Some(ContainerSummaryStateEnum::DEAD) => "dead",
        Some(ContainerSummaryStateEnum::STOPPING) => "stopping",
        Some(ContainerSummaryStateEnum::STOPPED) => "stopped",
        _ => "unknown",
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Take a disk snapshot: the df response when the daemon reports usage
/// summaries, the list endpoints when it does not — plus the networks,
/// which df never reports and both paths therefore read from the list
/// endpoints.
pub async fn snapshot(engine: &Engine) -> Result<DiskSnapshot, Error> {
    let df = engine.docker().df(None).await?;
    let modern = df.image_usage.is_some()
        || df.container_usage.is_some()
        || df.volume_usage.is_some()
        || df.build_cache_usage.is_some();
    let mut snap = if modern {
        from_df(&df)
    } else {
        from_lists(engine).await?
    };
    let (networks, networks_list) = networks_usage(engine).await?;
    snap.networks = networks;
    snap.networks_list = networks_list;
    Ok(snap)
}

/* ---------- prune ---------- */

/// One of the cleanup steps the page exposes — the prune verbs of the
/// Docker CLI, one per variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneTarget {
    /// `docker container prune` — stopped containers.
    Containers,
    /// `docker image prune` — dangling (untagged) images.
    Images,
    /// `docker image prune -a` — every image no container uses.
    AllImages,
    /// `docker volume prune -a` — every volume no container references,
    /// data included (the plain prune would miss all named volumes).
    Volumes,
    /// `docker network prune` — networks no live container is attached
    /// to (stopped containers don't hold a network).
    Networks,
    /// `docker builder prune` — unused build cache.
    BuildCache,
}

impl PruneTarget {
    /// The API's target string (`"containers"`, `"all-images"`, ...).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "containers" => Some(Self::Containers),
            "images" => Some(Self::Images),
            "all-images" => Some(Self::AllImages),
            "volumes" => Some(Self::Volumes),
            "networks" => Some(Self::Networks),
            "build-cache" => Some(Self::BuildCache),
            _ => None,
        }
    }

    /// The target as it goes back to the client.
    pub fn slug(&self) -> &'static str {
        match self {
            Self::Containers => "containers",
            Self::Images => "images",
            Self::AllImages => "all-images",
            Self::Volumes => "volumes",
            Self::Networks => "networks",
            Self::BuildCache => "build-cache",
        }
    }
}

/// What a prune removed, per the daemon's own report.
#[derive(Debug, Serialize)]
pub struct PruneReport {
    /// The target as requested.
    pub target: &'static str,
    /// Ids the daemon removed: container, volume, or network ids, or
    /// image ids (a pruned image can appear twice — untagged and
    /// deleted — which is what the daemon reports).
    pub deleted: Vec<String>,
    /// Bytes reclaimed, when the daemon reported a figure (networks
    /// never do).
    pub reclaimed: Option<u64>,
}

/// Run one prune operation and return the daemon's report.
pub async fn prune(engine: &Engine, target: PruneTarget) -> Result<PruneReport, Error> {
    let docker = engine.docker();
    let report = match target {
        PruneTarget::Containers => {
            let r = docker
                .prune_containers(None::<PruneContainersOptions>)
                .await?;
            PruneReport {
                target: target.slug(),
                deleted: r.containers_deleted.unwrap_or_default(),
                reclaimed: pos(r.space_reclaimed),
            }
        }
        // `docker image prune` removes dangling images — the daemon's
        // default with no filters; `-a` adds `dangling=false`, widening
        // the sweep to every image no container uses (the CLI sends
        // exactly that filter for `-a`).
        PruneTarget::Images | PruneTarget::AllImages => {
            let options = match target {
                PruneTarget::AllImages => {
                    let mut filters = HashMap::new();
                    filters.insert("dangling", vec!["false"]);
                    Some(PruneImagesOptionsBuilder::new().filters(&filters).build())
                }
                _ => None,
            };
            let r = docker.prune_images(options).await?;
            PruneReport {
                target: target.slug(),
                deleted: r
                    .images_deleted
                    .unwrap_or_default()
                    .into_iter()
                    .flat_map(|item| [item.untagged, item.deleted].into_iter().flatten())
                    .collect(),
                reclaimed: pos(r.space_reclaimed),
            }
        }
        PruneTarget::Volumes => {
            // `docker volume prune -a` semantics: the page's reclaimable
            // figure counts every unused volume, while a default prune
            // removes only anonymous ones — so send the same `all`
            // filter the CLI's `-a` sends. (The daemon never removes
            // non-local or option-backed volumes even with `all`, and
            // the df list — and so the card — already excludes them.)
            let mut filters = HashMap::new();
            filters.insert("all", vec!["true"]);
            let options = PruneVolumesOptionsBuilder::new().filters(&filters).build();
            let r = docker.prune_volumes(Some(options)).await?;
            PruneReport {
                target: target.slug(),
                deleted: r.volumes_deleted.unwrap_or_default(),
                reclaimed: pos(r.space_reclaimed),
            }
        }
        PruneTarget::Networks => {
            let r = docker.prune_networks(None::<PruneNetworksOptions>).await?;
            PruneReport {
                target: target.slug(),
                deleted: r.networks_deleted.unwrap_or_default(),
                // The networks endpoint reports no space figure.
                reclaimed: None,
            }
        }
        // The `-a` sweep (`docker builder prune -a` / `docker buildx prune
        // --all`): without `all` the daemon only removes cache records
        // that are neither shared nor internal/frontend, which on a
        // BuildKit daemon is typically nothing — most records are shared
        // between builds. Records a build is using are never removed,
        // `all` or not (the daemon only touches records no build holds).
        PruneTarget::BuildCache => {
            let options = PruneBuildOptionsBuilder::new().all(true).build();
            let r = docker.prune_build(Some(options)).await?;
            PruneReport {
                target: target.slug(),
                deleted: r.caches_deleted.unwrap_or_default(),
                reclaimed: pos(r.space_reclaimed),
            }
        }
    };
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{
        BuildCacheDiskUsage, ContainersDiskUsage, ImagesDiskUsage, MountPoint, VolumesDiskUsage,
    };

    /// A df response in the shape a modern daemon (API >= 1.52) sends:
    /// usage summaries plus the item arrays. Two images (one dangling),
    /// two containers (one running, one exited), two volumes (one in
    /// use), two cache records (one in use).
    fn df_fixture() -> SystemDataUsageResponse {
        let image = |id: &str, tags: Option<Vec<&str>>, size: i64, containers: i64| {
            serde_json::json!({
                "Id": format!("sha256:{id}"),
                "RepoTags": tags.map(|t| t.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "Created": 1700000000i64,
                "Size": size,
                "SharedSize": 10,
                "Containers": containers,
                "Labels": {"com.docker.compose.project": "faketest"},
            })
        };
        SystemDataUsageResponse {
            image_usage: Some(ImagesDiskUsage {
                total_count: Some(2),
                active_count: Some(1),
                reclaimable: Some(100),
                total_size: Some(300),
                items: Some(vec![
                    image("aaaaaaaaaaaa", Some(vec!["web:latest"]), 200, 1),
                    image("bbbbbbbbbbbb", None, 100, 0),
                ]),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn image_row_flags_dangling_and_unused() {
        let tags = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Dangling (no tags) and unused: prunable by both sweeps.
        let r = image_row("sha256:x", &tags(&[]), None, Some(5), None, Some(0), None);
        assert!(r.dangling && r.unused == Some(true) && r.prunable);
        assert_eq!(r.id, "x");
        // Tagged but unused: `image prune -a` would remove it.
        let r = image_row("x", &tags(&["web:latest"]), None, None, None, Some(0), None);
        assert!(!r.dangling && r.unused == Some(true) && r.prunable);
        // Tagged and used: nothing touches it.
        let r = image_row("x", &tags(&["web:latest"]), None, None, None, Some(2), None);
        assert!(!r.dangling && r.unused == Some(false) && !r.prunable);
        // Dangling but still referenced by a container: prune (dangling
        // sweep) removes it regardless — the CLI does.
        let r = image_row("x", &tags(&[]), None, None, None, Some(1), None);
        assert!(r.dangling && r.prunable);
        // Reference count unknown: only the dangling flag can claim it.
        let r = image_row("x", &tags(&["web:latest"]), None, None, None, None, None);
        assert!(!r.dangling && r.unused.is_none() && !r.prunable);
        let r = image_row("x", &tags(&[]), None, None, None, None, None);
        assert!(r.dangling && r.prunable);
    }

    #[test]
    fn container_prunable_means_stopped_not_paused_or_running() {
        let no_labels = None;
        for state in ["exited", "created", "dead"] {
            let r = container_row("ctr1", None, "img", state, "", None, None, no_labels);
            assert!(r.prunable, "{state} should be prunable");
        }
        for state in ["running", "paused", "restarting", "stopping", "removing"] {
            let r = container_row("ctr1", None, "img", state, "", None, None, no_labels);
            assert!(!r.prunable, "{state} should not be prunable");
        }
        // The name loses Docker's leading slash; compose labels map.
        let mut labels = HashMap::new();
        labels.insert(
            "com.docker.compose.project".to_string(),
            "faketest".to_string(),
        );
        labels.insert("com.docker.compose.service".to_string(), "web".to_string());
        let name = "/ctrweb".to_string();
        let r = container_row(
            "ctrweb",
            Some(&name),
            "img",
            "exited",
            "",
            None,
            Some(7),
            Some(&labels),
        );
        assert_eq!(r.name, "ctrweb");
        assert_eq!(r.project.as_deref(), Some("faketest"));
        assert_eq!(r.service.as_deref(), Some("web"));
    }

    #[test]
    fn volume_prunable_follows_the_reference_count() {
        let r = volume_row("v", "local", None, None, Some(3), Some(0), None);
        assert_eq!(r.prunable, Some(true));
        let r = volume_row("v", "local", None, None, None, Some(2), None);
        assert_eq!(r.prunable, Some(false));
        // Unknown reference count: no claim either way.
        let r = volume_row("v", "local", None, None, None, None, None);
        assert_eq!(r.prunable, None);
    }

    #[test]
    fn from_df_maps_summaries_and_rows() {
        let snap = from_df(&df_fixture());
        assert_eq!(snap.source, "df");
        assert_eq!(snap.note, None);
        assert_eq!(snap.images.total_count, 2);
        assert_eq!(snap.images.active_count, Some(1));
        assert_eq!(snap.images.total_size, Some(300));
        assert_eq!(snap.images.reclaimable, Some(100));
        // The dangling image is the unused one; the tagged one is in use.
        assert_eq!(snap.images_list.len(), 2);
        assert!(snap.images_list[1].dangling);
        assert!(!snap.images_list[0].dangling);
        // Categories the fixture leaves empty degrade to zeroed summaries.
        assert_eq!(snap.containers.total_count, 0);
        assert!(snap.containers_list.is_empty());
        assert!(snap.volumes_list.is_empty());
        assert!(snap.build_cache_list.is_empty());
    }

    #[test]
    fn from_df_tolerates_missing_item_fields() {
        // A df item missing everything but the id must still map (to a
        // row of unknowns), not sink the snapshot.
        let df = SystemDataUsageResponse {
            image_usage: Some(ImagesDiskUsage {
                total_count: Some(1),
                items: Some(vec![serde_json::json!({"Id": "sha256:only"})]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let snap = from_df(&df);
        assert_eq!(snap.images_list.len(), 1);
        assert_eq!(snap.images_list[0].id, "only");
        assert!(snap.images_list[0].dangling); // no tags reported
        assert_eq!(snap.images_list[0].size, None);
    }

    #[test]
    fn from_df_tolerates_null_labels() {
        // The daemon sends an explicit `"Labels": null` for label-less
        // objects (observed on Docker 29) — a bare-map field would sink
        // the whole row, so the df structs take Option.
        let df = SystemDataUsageResponse {
            volume_usage: Some(VolumesDiskUsage {
                total_count: Some(1),
                items: Some(vec![serde_json::json!({
                    "Name": "v1",
                    "Driver": "local",
                    "Labels": null,
                    "UsageData": {"RefCount": 0, "Size": 7},
                })]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let snap = from_df(&df);
        assert_eq!(snap.volumes_list.len(), 1);
        assert_eq!(snap.volumes_list[0].name, "v1");
        assert_eq!(snap.volumes_list[0].project, None);
        assert_eq!(snap.volumes_list[0].prunable, Some(true));
    }

    #[test]
    fn from_df_reads_omitted_figures_as_zero() {
        // The daemon omits zero-valued summary fields (Go's omitempty —
        // observed on Docker 29: an empty build cache arrives as `{}`, a
        // fully-used image set carries no `Reclaimable`, running
        // containers no `SizeRw`), so an absent figure is a known 0, not
        // "unknown". `docker system df` prints the same 0s.
        let df = SystemDataUsageResponse {
            image_usage: Some(ImagesDiskUsage {
                total_count: Some(2),
                active_count: Some(2),
                total_size: Some(300),
                reclaimable: None, // omitted: nothing unused
                ..Default::default()
            }),
            container_usage: Some(ContainersDiskUsage {
                total_count: Some(1),
                active_count: Some(1),
                ..Default::default() // no items, no sizes: all running
            }),
            volume_usage: Some(VolumesDiskUsage {
                total_count: Some(1),
                active_count: Some(1),
                ..Default::default()
            }),
            build_cache_usage: Some(BuildCacheDiskUsage::default()), // `{}`: empty cache
        };
        let snap = from_df(&df);
        assert_eq!(snap.images.reclaimable, Some(0));
        assert_eq!(snap.containers.total_size, Some(0));
        assert_eq!(snap.containers.reclaimable, Some(0));
        assert_eq!(snap.volumes.reclaimable, Some(0));
        assert_eq!(snap.build_cache.total_count, 0);
        assert_eq!(snap.build_cache.total_size, Some(0));
        assert_eq!(snap.build_cache.reclaimable, Some(0));
    }

    #[test]
    fn parse_target_accepts_the_api_strings() {
        assert_eq!(
            PruneTarget::parse("containers"),
            Some(PruneTarget::Containers)
        );
        assert_eq!(PruneTarget::parse("images"), Some(PruneTarget::Images));
        assert_eq!(
            PruneTarget::parse("all-images"),
            Some(PruneTarget::AllImages)
        );
        assert_eq!(PruneTarget::parse("volumes"), Some(PruneTarget::Volumes));
        assert_eq!(PruneTarget::parse("networks"), Some(PruneTarget::Networks));
        assert_eq!(
            PruneTarget::parse("build-cache"),
            Some(PruneTarget::BuildCache)
        );
        assert_eq!(PruneTarget::parse("system"), None);
        assert_eq!(PruneTarget::parse(""), None);
        assert_eq!(PruneTarget::BuildCache.slug(), "build-cache");
    }

    #[test]
    fn network_row_follows_the_daemons_prune_rules() {
        // The daemon's prune walks the networks, skips the predefined
        // ones (libnetwork's IsPredefined: bridge/host/none), the
        // config-only placeholders and the ingress mesh, and removes
        // everything left without an endpoint — where a stopped
        // container holds none.
        let attached: HashSet<String> = ["netkeep"].iter().map(|s| s.to_string()).collect();
        let row = |n: Network| network_row(&n, &attached);

        let bridge = row(Network {
            name: Some("bridge".into()),
            id: Some("0123456789abcdef0123".into()),
            driver: Some("bridge".into()),
            ..Default::default()
        });
        assert_eq!(bridge.id, "0123456789ab");
        assert!(!bridge.in_use && !bridge.prunable);

        let netkeep = row(Network {
            name: Some("netkeep".into()),
            driver: Some("bridge".into()),
            labels: Some(HashMap::from([(
                "com.docker.compose.project".to_string(),
                "demo".to_string(),
            )])),
            ..Default::default()
        });
        assert!(netkeep.in_use);
        assert!(!netkeep.prunable);
        assert_eq!(netkeep.project.as_deref(), Some("demo"));

        let netgone = row(Network {
            name: Some("netgone".into()),
            driver: Some("bridge".into()),
            ..Default::default()
        });
        assert!(!netgone.in_use && netgone.prunable);

        let config_only = row(Network {
            name: Some("netcfg".into()),
            config_only: Some(true),
            ..Default::default()
        });
        assert!(!config_only.prunable);

        let ingress = row(Network {
            name: Some("ingress".into()),
            ingress: Some(true),
            ..Default::default()
        });
        assert!(!ingress.prunable);
    }

    #[test]
    fn short_id_trims_prefix_and_length() {
        assert_eq!(short_id("sha256:0123456789abcdef0123"), "0123456789ab");
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn helpers_filter_the_not_available_sentinels() {
        // -1 is the daemons' "not computed"; 0 is a real zero.
        assert_eq!(nonneg(Some(-1)), None);
        assert_eq!(nonneg(Some(0)), Some(0));
        assert_eq!(pos(Some(-1)), None);
        assert_eq!(pos(Some(0)), Some(0));
        assert_eq!(pos(None), None);
        // sum_known distinguishes "nothing known" from "zero".
        assert_eq!(sum_known([None, None]), None);
        assert_eq!(sum_known([Some(0), None]), Some(0));
        assert_eq!(sum_known([Some(2), Some(3)]), Some(5));
        // An empty label value counts as absent.
        let mut labels = HashMap::new();
        labels.insert("k".to_string(), String::new());
        assert_eq!(label(Some(&labels), "k"), None);
        assert_eq!(label(None, "k"), None);
    }

    #[test]
    fn state_str_maps_the_summary_enum() {
        assert_eq!(
            state_str(&Some(ContainerSummaryStateEnum::RUNNING)),
            "running"
        );
        assert_eq!(
            state_str(&Some(ContainerSummaryStateEnum::EXITED)),
            "exited"
        );
        assert_eq!(
            state_str(&Some(ContainerSummaryStateEnum::CREATED)),
            "created"
        );
        assert_eq!(state_str(&None), "unknown");
    }

    #[test]
    fn mount_point_type_is_a_plain_string() {
        // The lists path keys volume reference counting off the mount
        // type; guard the assumption that it compares as "volume".
        let m = MountPoint {
            typ: Some("volume".to_string()),
            name: Some("v1".to_string()),
            ..Default::default()
        };
        assert_eq!(m.typ.as_deref(), Some("volume"));
    }
}
