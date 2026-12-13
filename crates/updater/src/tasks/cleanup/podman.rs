use crate::ctx::{RunContext, snip};
use crate::model::{
    MANAGED_EPHEMERAL_LABELS, PROTECTED_CONTAINER_NAMES, PodmanTierBreakdown, Status, TaskResult,
};
use crate::paths::system_bin_exists;
use rustix::fs::statvfs;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

const PODMAN_INSPECT_BATCH_SIZE: usize = 50;

const EPHEM_REPOS: &[&str] = &[
    "localhost/standin",
    "localhost/ci-local/",
    "localhost/sigtunnel-api-rust-test",
    "localhost/sigtunnel-api-buildtime",
    "localhost/mytakes-api-ci",
    "localhost/lab-",
];

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_eligible_container_state(state: &str) -> bool {
    matches!(state, "exited" | "created")
}

fn has_protected_name(names: &[&str]) -> bool {
    names
        .iter()
        .any(|n| PROTECTED_CONTAINER_NAMES.contains(&n.trim_start_matches('/')))
}

/// Affirmative managed ephemeral ownership check (R2-06):
/// Requires an explicit management label (`ai-control.ephemeral=true` or `sigtunnel.ephemeral=true`)
/// and rejects protected container names — NEVER guesses from container name prefixes like `tmp-`!
/// Validate a canonical Podman container or image hex identifier (R7-03).
/// Accepts optional `sha256:` prefix followed by 12..=64 ASCII hex digits, normalizing to lowercase hex.
/// Rejects name-like strings (`localhost/prod:latest`), flags, whitespace, and multibyte UTF-8!
pub fn normalize_podman_hex_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    if !(12..=64).contains(&hex.len()) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// Validate a Podman volume name: non-empty, no leading `-`, no whitespace/control chars/slashes (R7-03).
pub fn is_valid_podman_volume_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && trimmed.len() <= 255
        && !trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
}

/// Validate a Podman container name (stripping optional single leading `/`, matching `[A-Za-z0-9_.-]+`, no leading `-`) (R8-02).
pub fn is_valid_podman_container_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    let name = trimmed.strip_prefix('/').unwrap_or(trimmed);
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Strictly parse quiet line-oriented hex ID lists (`podman images -a --filter dangling=true -q`).
pub fn parse_podman_quiet_hex_ids(label: &str, raw: &str) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(norm) = normalize_podman_hex_id(trimmed) else {
            return Err(format!(
                "Podman returned malformed quiet ID output ({label} line {}): invalid hex ID",
                idx + 1
            ));
        };
        ids.push(norm);
    }
    Ok(ids)
}

/// Strictly parse quiet line-oriented volume name lists (`podman volume ls --filter dangling=true --format {{.Name}}`).
pub fn parse_podman_quiet_volume_names(label: &str, raw: &str) -> Result<HashSet<String>, String> {
    let mut names = HashSet::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_valid_podman_volume_name(trimmed) {
            return Err(format!(
                "Podman returned malformed quiet volume output ({label} line {}): invalid volume name",
                idx + 1
            ));
        }
        names.insert(trimmed.to_string());
    }
    Ok(names)
}

fn has_affirmative_managed_label(container: &serde_json::Value) -> bool {
    let Some(labels) = container.get("Labels").and_then(|v| v.as_object()) else {
        return false;
    };
    MANAGED_EPHEMERAL_LABELS.iter().any(|(k, expected)| {
        labels
            .get(*k)
            .and_then(|v| v.as_str())
            .is_some_and(|val| val.trim().eq_ignore_ascii_case(expected))
    })
}

fn is_ephem_image_tag(tag: &str) -> bool {
    EPHEM_REPOS.iter().any(|p| tag.starts_with(p))
}

fn is_non_dangling_image_tag(tag: &str) -> bool {
    let trimmed = tag.trim();
    !trimmed.is_empty() && trimmed != "<none>:<none>" && trimmed != "<none>"
}

/// Collect real (non-placeholder) tags from BOTH `Names` and `RepoTags` so an empty `Names: []`
/// can NEVER mask populated `RepoTags` (R19-10).
fn collect_combined_image_tags(im: &serde_json::Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tags = Vec::new();
    for field in ["Names", "RepoTags"] {
        if let Some(arr) = im.get(field).and_then(|v| v.as_array()) {
            for entry in arr.iter().filter_map(|v| v.as_str()) {
                let trimmed = entry.trim();
                if is_non_dangling_image_tag(trimmed) && seen.insert(trimmed.to_string()) {
                    tags.push(trimmed.to_string());
                }
            }
        }
    }
    tags
}

/// Parse a Podman image `Created` timestamp (Unix epoch integer OR RFC3339 string).
/// Returns `None` on missing, non-positive, or unparseable timestamps (R9-03).
pub fn parse_podman_created_epoch(val: &serde_json::Value) -> Option<i64> {
    if let Some(ts) = val.as_i64() {
        return (ts > 0).then_some(ts);
    }
    if let Some(s) = val.as_str() {
        return chrono::DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|dt| dt.timestamp())
            .filter(|&ts| ts > 0);
    }
    None
}

/// Authoritative Deep Clean tagged-image eligibility rule shared by discovery AND live reinspection (R9-03):
/// - Requires non-empty `tags` and valid `created_epoch > 0`.
/// - A fresh image (`created_epoch >= age_cutoff`) is ONLY eligible if ALL of its live tags match
///   ephemeral CI prefixes (`EPHEM_REPOS`). If ANY tag is a non-CI / release tag and the image is
///   fresh, it MUST be protected!
fn is_deep_clean_eligible_tagged_image(tags: &[&str], created_epoch: i64, age_cutoff: i64) -> bool {
    if tags.is_empty() || created_epoch <= 0 {
        return false;
    }
    let all_ephem = tags.iter().all(|t| is_ephem_image_tag(t));
    all_ephem || created_epoch < age_cutoff
}

#[derive(Debug, Default)]
pub struct PodmanPlan {
    pub ephemeral_cids: Vec<String>,
    pub protected_container_count: usize,
    pub protected_images: HashSet<String>,
    pub anon_dangling_vols: Vec<String>,
    pub dang_imgs: Vec<String>,
    pub deep_img_ids: Vec<String>,
    pub est_bytes: u64,
    pub item_count: usize,
    pub unknown_size_items: usize,
}

/// Pure, testable Podman selection policy (AC-SEC-10 + R2-06 + R2-11 + R2-12 + R18-10):
/// - Requires affirmative container state (`exited` or `created`, NEVER `paused`/`restarting`/malformed).
/// - Requires affirmative management label (`ai-control.ephemeral=true` or `sigtunnel.ephemeral=true`).
/// - Always protects `PROTECTED_CONTAINER_NAMES` (`mt-local-pg`, `mt-local-cognito`).
/// - Requires affirmative `Anonymous == true` AND `dangling=true` AND 64-hex name on volumes.
/// - Fails closed (`Err`) if `images -a` and `images --filter dangling=true` contradict each other
///   (e.g. an image is marked `Dangling: false` or carries real repo tags in `images -a` while also
///   appearing in `--filter dangling=true`).
pub fn select_podman_targets(
    containers: &[serde_json::Value],
    volumes: &[serde_json::Value],
    dangling_vols: &HashSet<String>,
    dang_imgs: &[String],
    all_imgs: &[serde_json::Value],
    rank: u8,
    age_cutoff: i64,
) -> Result<PodmanPlan, String> {
    let mut ephemeral_cids = Vec::new();
    let mut seen_container_ids = HashSet::new();
    let mut protected_mounts = HashSet::new();
    let mut protected_images = HashSet::new();

    for c in containers {
        let cid = c
            .get("Id")
            .or_else(|| c.get("ID"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id);
        // R20-07: Enforce global normalized container-ID uniqueness across the entire inventory
        // BEFORE chunking into 50-ID inspect batches!
        if let Some(ref norm_cid) = cid
            && !seen_container_ids.insert(norm_cid.clone())
        {
            return Err(format!(
                "Podman returned duplicate container ID {norm_cid} in `podman ps -a` inventory"
            ));
        }
        let names: Vec<&str> = match c.get("Names") {
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).collect(),
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            _ => Vec::new(),
        };
        let state = c
            .get("State")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let img_id = c
            .get("ImageID")
            .or_else(|| c.get("ImageId"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id);

        let is_ephemeral = cid.is_some()
            && !has_protected_name(&names)
            && is_eligible_container_state(&state)
            && has_affirmative_managed_label(c);
        if is_ephemeral {
            if let Some(norm_cid) = cid {
                ephemeral_cids.push(norm_cid);
            }
        } else {
            if let Some(norm_img) = img_id {
                let short_img: String = norm_img.chars().take(12).collect();
                protected_images.insert(norm_img);
                protected_images.insert(short_img);
            }
            if let Some(mounts) = c.get("Mounts").and_then(|v| v.as_array()) {
                for m in mounts {
                    if let Some(s) = m.as_str() {
                        protected_mounts.insert(s.to_string());
                    } else if let Some(obj) = m.as_object() {
                        for k in ["Name", "Source", "Destination"] {
                            if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
                                protected_mounts.insert(s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut anon_dangling_vols: Vec<String> = volumes
        .iter()
        .filter_map(|v| {
            let vname = v.get("Name")?.as_str()?;
            if !is_hex64(vname) {
                return None;
            }
            // AC-SEC-10 + R9-05: Require affirmative Anonymous == true AND MountCount == Some(0)!
            if v.get("Anonymous").and_then(|a| a.as_bool()) != Some(true) {
                return None;
            }
            if v.get("MountCount").and_then(|m| m.as_u64()) != Some(0) {
                return None;
            }
            if dangling_vols.contains(vname) && !protected_mounts.contains(vname) {
                Some(vname.to_string())
            } else {
                None
            }
        })
        .collect();
    anon_dangling_vols.sort();

    let dang_set: HashSet<String> = dang_imgs
        .iter()
        .filter_map(|s| normalize_podman_hex_id(s))
        .flat_map(|norm| {
            let short: String = norm.chars().take(12).collect();
            [norm, short]
        })
        .collect();
    let mut dang_est = 0u64;
    let mut planned_dang_imgs: Vec<String> = Vec::new();
    let mut deep_img_ids = Vec::new();
    let mut deep_img_est = 0u64;
    #[derive(PartialEq, Eq)]
    struct SeenImageMeta {
        dangling: Option<bool>,
        tags: BTreeSet<String>,
        size: Option<u64>,
        created_epoch: Option<i64>,
    }
    let mut seen_all_img_records: HashMap<String, SeenImageMeta> = HashMap::new();
    let mut matched_dang_seen: HashSet<String> = HashSet::new();
    let mut unknown_img_count = 0usize;

    for im in all_imgs {
        let Some(iid) = im
            .get("Id")
            .or_else(|| im.get("ID"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id)
        else {
            continue;
        };
        let short_id: String = iid.chars().take(12).collect();
        let dangling_flag = im.get("Dangling").and_then(|v| v.as_bool());
        let combined_tags = collect_combined_image_tags(im);
        let tag_set: BTreeSet<String> = combined_tags.iter().cloned().collect();
        let known_sz = im
            .get("VirtualSize")
            .or_else(|| im.get("Size"))
            .and_then(|v| v.as_u64())
            .filter(|&b| b > 0);
        let created_epoch = im.get("Created").and_then(parse_podman_created_epoch);
        let in_dang_filter = dang_set.contains(&iid) || dang_set.contains(&short_id);
        let explicit_not_dangling = dangling_flag == Some(false);
        let has_real_tags = !tag_set.is_empty();

        // R18-10 + R19-10 + R20-06: Reject contradictory metadata BEFORE deduplicating!
        // 1) A single record claiming `Dangling: true` while also listing real tags in Names/RepoTags.
        if dangling_flag == Some(true) && has_real_tags {
            return Err(format!(
                "Podman returned contradictory image metadata for {iid}: `Dangling=true` with live tags {combined_tags:?}"
            ));
        }
        // 2) `images -a` saying `Dangling: false` or listing real tags while `--filter dangling=true` includes it.
        if in_dang_filter && (explicit_not_dangling || has_real_tags) {
            return Err(format!(
                "Podman returned contradictory dangling image inventory for {iid}: `images -a` reports Dangling={dangling_flag:?}, tags={combined_tags:?} while `--filter dangling=true` includes it"
            ));
        }
        // 3) Duplicate image ID records in `images -a` with conflicting `Dangling`, tags, size, or Created timestamp.
        let cur_meta = SeenImageMeta {
            dangling: dangling_flag,
            tags: tag_set,
            size: known_sz,
            created_epoch,
        };
        if let Some(prev) = seen_all_img_records.get(&iid) {
            if *prev != cur_meta {
                return Err(format!(
                    "Podman returned contradictory duplicate image records for {iid}: previous (Dangling={:?}, tags={:?}, size={:?}, created={:?}) vs (Dangling={:?}, tags={:?}, size={:?}, created={:?})",
                    prev.dangling,
                    prev.tags,
                    prev.size,
                    prev.created_epoch,
                    cur_meta.dangling,
                    cur_meta.tags,
                    cur_meta.size,
                    cur_meta.created_epoch
                ));
            }
            continue;
        }
        seen_all_img_records.insert(iid.clone(), cur_meta);

        if protected_images.contains(&iid) || protected_images.contains(&short_id) {
            continue;
        }
        let confirmed_dangling = !explicit_not_dangling && in_dang_filter;
        // R17-11 + R18-10 + R19-03: Only images consistently confirmed in Podman's dangling set enter
        // `planned_dang_imgs`, and Safe/Deep live execution removes ONLY those verified IDs via
        // per-chunk `image inspect` + `podman rmi --no-prune -- <id>...` (never unpinned `image prune -f`)!
        if confirmed_dangling {
            matched_dang_seen.insert(iid.clone());
            matched_dang_seen.insert(short_id);
            planned_dang_imgs.push(iid);
            if let Some(sz) = known_sz {
                dang_est = dang_est.saturating_add(sz);
            } else {
                unknown_img_count = unknown_img_count.saturating_add(1);
            }
            continue;
        }
        if combined_tags.is_empty() {
            // Unnamed intermediate/non-dangling parent layer not returned by `--filter dangling=true`:
            // NOT pruned by Safe/Deep `--no-prune` `rmi`, so never counted as reclaimable!
            continue;
        }
        if rank >= 2 {
            let created = created_epoch.unwrap_or(0);
            let tag_refs: Vec<&str> = combined_tags.iter().map(String::as_str).collect();
            if rank >= 3 || is_deep_clean_eligible_tagged_image(&tag_refs, created, age_cutoff) {
                deep_img_ids.push(iid);
                if let Some(sz) = known_sz {
                    deep_img_est = deep_img_est.saturating_add(sz);
                } else {
                    unknown_img_count = unknown_img_count.saturating_add(1);
                }
            }
        }
    }
    for d in dang_imgs {
        let Some(norm_d) = normalize_podman_hex_id(d) else {
            continue;
        };
        let short_d: String = norm_d.chars().take(12).collect();
        if protected_images.contains(&norm_d) || protected_images.contains(&short_d) {
            continue;
        }
        if !matched_dang_seen.contains(&norm_d) && !matched_dang_seen.contains(&short_d) {
            matched_dang_seen.insert(norm_d.clone());
            matched_dang_seen.insert(short_d);
            planned_dang_imgs.push(norm_d);
            unknown_img_count = unknown_img_count.saturating_add(1);
        }
    }

    let est_bytes = if rank >= 2 {
        dang_est.saturating_add(deep_img_est)
    } else {
        dang_est
    };
    // R16-12 / R17-11: Count every distinct item from the EXACT SAME authoritative candidate sets
    // (`ephemeral_cids`, `anon_dangling_vols`, `planned_dang_imgs`, `deep_img_ids`) used by live
    // execution — zero double-counting and zero estimate/execution disagreement!
    let unknown_size_items = ephemeral_cids
        .len()
        .saturating_add(anon_dangling_vols.len())
        .saturating_add(unknown_img_count);
    let item_count = ephemeral_cids
        .len()
        .saturating_add(anon_dangling_vols.len())
        .saturating_add(planned_dang_imgs.len())
        .saturating_add(deep_img_ids.len());
    Ok(PodmanPlan {
        protected_container_count: containers.len().saturating_sub(ephemeral_cids.len()),
        protected_images,
        ephemeral_cids,
        anon_dangling_vols,
        dang_imgs: planned_dang_imgs,
        deep_img_ids,
        est_bytes,
        item_count,
        unknown_size_items,
    })
}

/// Strictly validate `podman container inspect --format json` BEFORE live `podman rm` (R8-02):
/// enforces an EXACT 1-to-1 bijection between requested container IDs and returned rows (rejecting
/// missing rows, duplicate IDs, unknown IDs, invalid container names, malformed `Mounts`,
/// missing/non-false running/paused/restarting booleans, protected names, or missing ephemeral labels).
pub fn validate_container_reinspect_json(
    inspect_stdout: &str,
    expected_cids: &[String],
) -> Result<Vec<String>, String> {
    let mut expected = HashSet::new();
    for raw in expected_cids {
        let Some(norm) = normalize_podman_hex_id(raw) else {
            return Err(format!(
                "podman container inspect requested invalid hex ID: {raw}"
            ));
        };
        if !expected.insert(norm) {
            return Err("podman container inspect requested duplicate container IDs".to_string());
        }
    }
    let trimmed = inspect_stdout.trim();
    if trimmed.is_empty() {
        return Err("podman container inspect returned empty output".to_string());
    }
    let val: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("podman container inspect returned malformed JSON: {e}"))?;
    let Some(items) = val.as_array() else {
        return Err("podman container inspect returned non-array JSON".to_string());
    };
    if items.len() != expected.len() {
        return Err(format!(
            "podman container inspect count mismatch: requested {}, received {}",
            expected.len(),
            items.len()
        ));
    }

    let mut seen = HashSet::new();
    let mut verified = Vec::with_capacity(expected.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!(
                "podman container inspect[{idx}]: expected JSON object"
            ));
        };
        let Some(cid) = obj
            .get("Id")
            .or_else(|| obj.get("ID"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id)
        else {
            return Err(format!(
                "podman container inspect[{idx}]: missing or invalid canonical hex Id"
            ));
        };
        if !expected.contains(&cid) {
            return Err(format!(
                "podman container inspect[{idx}]: returned unexpected container ID {cid}"
            ));
        }
        if !seen.insert(cid.clone()) {
            return Err(format!(
                "podman container inspect[{idx}]: returned duplicate container ID {cid}"
            ));
        }
        let Some(name_raw) = obj.get("Name").and_then(|v| v.as_str()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing string Name"
            ));
        };
        if !is_valid_podman_container_name(name_raw) {
            return Err(format!(
                "podman container inspect[{idx}]: invalid container Name"
            ));
        }
        let clean_name = name_raw.trim().strip_prefix('/').unwrap_or(name_raw.trim());
        if has_protected_name(&[clean_name]) {
            return Err(format!(
                "podman container inspect[{idx}]: container {clean_name} is protected"
            ));
        }
        validate_container_mounts(obj, "podman container inspect", idx)?;

        let Some(state_obj) = obj.get("State").and_then(|v| v.as_object()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing State object"
            ));
        };
        let Some(status) = state_obj.get("Status").and_then(|v| v.as_str()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing State.Status string"
            ));
        };
        let Some(running) = state_obj.get("Running").and_then(|v| v.as_bool()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing State.Running bool"
            ));
        };
        let Some(paused) = state_obj.get("Paused").and_then(|v| v.as_bool()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing State.Paused bool"
            ));
        };
        let Some(restarting) = state_obj.get("Restarting").and_then(|v| v.as_bool()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing State.Restarting bool"
            ));
        };
        if running
            || paused
            || restarting
            || !is_eligible_container_state(&status.to_ascii_lowercase())
        {
            return Err(format!(
                "podman container inspect[{idx}]: container {cid} is no longer eligible (status={status}, running={running}, paused={paused}, restarting={restarting})"
            ));
        }
        let Some(cfg_obj) = obj.get("Config").and_then(|v| v.as_object()) else {
            return Err(format!(
                "podman container inspect[{idx}]: missing Config object"
            ));
        };
        validate_opt_labels(cfg_obj, "podman container inspect.Config", idx)?;
        let has_label = cfg_obj
            .get("Labels")
            .and_then(|v| v.as_object())
            .is_some_and(|labels| {
                MANAGED_EPHEMERAL_LABELS.iter().any(|(k, exp)| {
                    labels
                        .get(*k)
                        .and_then(|v| v.as_str())
                        .is_some_and(|val| val.trim().eq_ignore_ascii_case(exp))
                })
            });
        if !has_label {
            return Err(format!(
                "podman container inspect[{idx}]: container {cid} lacks affirmative ephemeral label"
            ));
        }
        verified.push(cid);
    }
    if seen.len() != expected.len() {
        return Err(format!(
            "podman container inspect incomplete coverage: verified {} of {}",
            seen.len(),
            expected.len()
        ));
    }
    Ok(verified)
}

/// Strictly validate `podman image inspect --format json` BEFORE live Deep Clean `podman rmi` (R8-02/R9-03):
/// enforces exact 1-to-1 unique coverage between requested image IDs and returned records AND reevaluates
/// LIVE `RepoTags` + LIVE `Created` age + `protected_images` eligibility right before removal —
/// aborting if a fresh image was retagged to a protected release tag, became protected, or lacks
/// required `RepoTags` / `Created` eligibility metadata!
pub fn validate_image_reinspect_json(
    inspect_stdout: &str,
    expected_iids: &[String],
    age_cutoff: i64,
    protected_images: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let mut expected = HashSet::new();
    for raw in expected_iids {
        let Some(norm) = normalize_podman_hex_id(raw) else {
            return Err(format!(
                "podman image inspect requested invalid hex ID: {raw}"
            ));
        };
        if !expected.insert(norm) {
            return Err("podman image inspect requested duplicate image IDs".to_string());
        }
    }
    let items = parse_podman_json_inventory(
        PodmanInventoryKind::Images,
        "podman image inspect",
        inspect_stdout,
    )?;
    if items.len() != expected.len() {
        return Err(format!(
            "podman image inspect count mismatch: requested {}, received {}",
            expected.len(),
            items.len()
        ));
    }
    let mut seen = HashSet::new();
    let mut verified = Vec::with_capacity(expected.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(iid) = item
            .get("Id")
            .or_else(|| item.get("ID"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id)
        else {
            return Err(format!(
                "podman image inspect[{idx}]: missing or invalid canonical hex Id"
            ));
        };
        if !expected.contains(&iid) {
            return Err(format!(
                "podman image inspect[{idx}]: returned unexpected image ID {iid}"
            ));
        }
        if !seen.insert(iid.clone()) {
            return Err(format!(
                "podman image inspect[{idx}]: returned duplicate image ID {iid}"
            ));
        }
        let short_id: String = iid.chars().take(12).collect();
        if protected_images.contains(&iid) || protected_images.contains(&short_id) {
            return Err(format!(
                "podman image inspect[{idx}]: image {iid} is protected by a container"
            ));
        }
        let Some(tags_arr) = item.get("RepoTags").and_then(|v| v.as_array()) else {
            return Err(format!(
                "podman image inspect[{idx}]: missing or non-array RepoTags for image {iid}"
            ));
        };
        let mut tags: Vec<&str> = tags_arr
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .collect();
        if tags.is_empty() || tags.len() != tags_arr.len() {
            return Err(format!(
                "podman image inspect[{idx}]: image {iid} has empty/changed RepoTags scope"
            ));
        }
        if let Some(names_arr) = item.get("Names").and_then(|v| v.as_array()) {
            for extra in names_arr
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| is_non_dangling_image_tag(s))
            {
                if !tags.contains(&extra) {
                    tags.push(extra);
                }
            }
        }
        let Some(created_epoch) = item.get("Created").and_then(parse_podman_created_epoch) else {
            return Err(format!(
                "podman image inspect[{idx}]: missing or unparseable Created timestamp for image {iid}"
            ));
        };
        if !is_deep_clean_eligible_tagged_image(&tags, created_epoch, age_cutoff) {
            return Err(format!(
                "podman image inspect[{idx}]: image {iid} is no longer Deep-Clean eligible (live RepoTags={tags:?}, created={created_epoch} >= cutoff={age_cutoff})"
            ));
        }
        verified.push(iid);
    }
    if seen.len() != expected.len() {
        return Err(format!(
            "podman image inspect incomplete coverage: verified {} of {}",
            seen.len(),
            expected.len()
        ));
    }
    Ok(verified)
}

/// Strictly validate `podman image inspect --format json` BEFORE live Safe/Deep dangling-image
/// `podman rmi -- <id>...` (R18-10):
/// enforces exact 1-to-1 unique coverage between requested dangling image IDs and returned records,
/// rejects protected images, rejects `Dangling == false`, requires `RepoTags` to be present and
/// carry ZERO real tags (null, empty, or `<none>:<none>` only), and rejects any real tag in `Names`.
pub fn validate_dangling_image_reinspect_json(
    inspect_stdout: &str,
    expected_iids: &[String],
    protected_images: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let mut expected = HashSet::new();
    for raw in expected_iids {
        let Some(norm) = normalize_podman_hex_id(raw) else {
            return Err(format!(
                "podman dangling image inspect requested invalid hex ID: {raw}"
            ));
        };
        if !expected.insert(norm) {
            return Err("podman dangling image inspect requested duplicate image IDs".to_string());
        }
    }
    let items = parse_podman_json_inventory(
        PodmanInventoryKind::Images,
        "podman dangling image inspect",
        inspect_stdout,
    )?;
    if items.len() != expected.len() {
        return Err(format!(
            "podman dangling image inspect count mismatch: requested {}, received {}",
            expected.len(),
            items.len()
        ));
    }
    let mut seen = HashSet::new();
    let mut verified = Vec::with_capacity(expected.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(iid) = item
            .get("Id")
            .or_else(|| item.get("ID"))
            .and_then(|v| v.as_str())
            .and_then(normalize_podman_hex_id)
        else {
            return Err(format!(
                "podman dangling image inspect[{idx}]: missing or invalid canonical hex Id"
            ));
        };
        if !expected.contains(&iid) {
            return Err(format!(
                "podman dangling image inspect[{idx}]: returned unexpected image ID {iid}"
            ));
        }
        if !seen.insert(iid.clone()) {
            return Err(format!(
                "podman dangling image inspect[{idx}]: returned duplicate image ID {iid}"
            ));
        }
        let short_id: String = iid.chars().take(12).collect();
        if protected_images.contains(&iid) || protected_images.contains(&short_id) {
            return Err(format!(
                "podman dangling image inspect[{idx}]: image {iid} is protected by a container"
            ));
        }
        if item.get("Dangling").and_then(|v| v.as_bool()) == Some(false) {
            return Err(format!(
                "podman dangling image inspect[{idx}]: image {iid} is marked Dangling=false"
            ));
        }
        let Some(repo_tags_val) = item.get("RepoTags") else {
            return Err(format!(
                "podman dangling image inspect[{idx}]: missing RepoTags field for image {iid}"
            ));
        };
        match repo_tags_val {
            serde_json::Value::Null => {}
            serde_json::Value::Array(arr) => {
                if let Some(tag) = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .find(|t| is_non_dangling_image_tag(t))
                {
                    return Err(format!(
                        "podman dangling image inspect[{idx}]: image {iid} now carries tag {tag:?}"
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "podman dangling image inspect[{idx}]: RepoTags must be null or array for image {iid}"
                ));
            }
        }
        if let Some(names_arr) = item.get("Names").and_then(|v| v.as_array())
            && let Some(tag) = names_arr
                .iter()
                .filter_map(|v| v.as_str())
                .find(|t| is_non_dangling_image_tag(t))
        {
            return Err(format!(
                "podman dangling image inspect[{idx}]: image {iid} now carries name {tag:?}"
            ));
        }
        verified.push(iid);
    }
    if seen.len() != expected.len() {
        return Err(format!(
            "podman dangling image inspect incomplete coverage: verified {} of {}",
            seen.len(),
            expected.len()
        ));
    }
    Ok(verified)
}

/// Strictly validate live `podman volume ls --filter dangling=true --format json` BEFORE live `podman volume rm` (R8-02/R9-05):
/// requires valid unique volume records AND reconfirms BOTH live dangling presence AND affirmative
/// `Anonymous == Some(true)` AND affirmative `MountCount == Some(0)` (omitted `MountCount` is REFUSED!)
/// for EVERY requested candidate volume — aborting on any missing, duplicated, non-anonymous, or unconfirmed volume!
pub fn validate_volume_reinspect_json(
    dangling_json_stdout: &str,
    expected_vols: &[String],
) -> Result<Vec<String>, String> {
    let mut expected_unique = HashSet::new();
    for v in expected_vols {
        if !is_valid_podman_volume_name(v) || !is_hex64(v) {
            return Err(format!(
                "podman volume re-check requested invalid anonymous volume name: {v}"
            ));
        }
        if !expected_unique.insert(v.as_str()) {
            return Err("podman volume re-check requested duplicate volume names".to_string());
        }
    }
    let items = parse_podman_json_inventory(
        PodmanInventoryKind::Volumes,
        "podman volume ls --filter dangling=true (re-check)",
        dangling_json_stdout,
    )?;
    let mut by_name: std::collections::HashMap<String, &serde_json::Value> =
        std::collections::HashMap::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(name) = item.get("Name").and_then(|v| v.as_str()) else {
            return Err(format!(
                "podman volume re-check[{idx}]: missing string Name"
            ));
        };
        if by_name.insert(name.to_string(), item).is_some() {
            return Err(format!(
                "podman volume re-check[{idx}]: returned duplicate volume Name {name}"
            ));
        }
    }
    let mut verified = Vec::with_capacity(expected_vols.len());
    for req in expected_vols {
        let Some(rec) = by_name.get(req.as_str()) else {
            return Err(format!(
                "podman volume re-check: requested volume {req} missing from live dangling list"
            ));
        };
        if rec.get("Anonymous").and_then(|v| v.as_bool()) != Some(true) {
            return Err(format!(
                "podman volume re-check: volume {req} did not reconfirm Anonymous == true"
            ));
        }
        if rec.get("MountCount").and_then(|v| v.as_u64()) != Some(0) {
            return Err(format!(
                "podman volume re-check: volume {req} did not affirmatively confirm MountCount == 0"
            ));
        }
        verified.push(req.clone());
    }
    Ok(verified)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodmanInventoryKind {
    Containers,
    Volumes,
    Images,
}

fn validate_opt_string(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    label: &str,
    idx: usize,
) -> Result<(), String> {
    if let Some(v) = obj.get(key)
        && !v.is_null()
        && !v.is_string()
    {
        return Err(format!(
            "Podman returned malformed JSON inventory ({label}[{idx}].{key}): expected string"
        ));
    }
    Ok(())
}

fn validate_opt_string_array(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    label: &str,
    idx: usize,
    allow_single_string: bool,
) -> Result<(), String> {
    if let Some(v) = obj.get(key)
        && !v.is_null()
    {
        if allow_single_string && v.is_string() {
            return Ok(());
        }
        let Some(arr) = v.as_array() else {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].{key}): expected string array"
            ));
        };
        if !arr.iter().all(|x| x.is_string()) {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].{key}): array element is not a string"
            ));
        }
    }
    Ok(())
}

fn validate_opt_labels(
    obj: &serde_json::Map<String, serde_json::Value>,
    label: &str,
    idx: usize,
) -> Result<(), String> {
    if let Some(v) = obj.get("Labels")
        && !v.is_null()
    {
        let Some(map) = v.as_object() else {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].Labels): expected object or null"
            ));
        };
        if !map.values().all(|val| val.is_string()) {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].Labels): label value is not a string"
            ));
        }
    }
    Ok(())
}

fn validate_container_mounts(
    obj: &serde_json::Map<String, serde_json::Value>,
    label: &str,
    idx: usize,
) -> Result<(), String> {
    let Some(m) = obj.get("Mounts") else {
        return Ok(());
    };
    if m.is_null() {
        return Ok(());
    }
    let Some(arr) = m.as_array() else {
        return Err(format!(
            "Podman returned malformed JSON inventory ({label}[{idx}].Mounts): expected array or null"
        ));
    };
    for (j, entry) in arr.iter().enumerate() {
        if let Some(s) = entry.as_str() {
            if s.trim().is_empty() {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Mounts[{j}]): empty mount string"
                ));
            }
            continue;
        }
        let Some(mobj) = entry.as_object() else {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].Mounts[{j}]): expected mount object or string"
            ));
        };
        for field in ["Type", "Name", "Source", "Destination"] {
            if let Some(v) = mobj.get(field)
                && !v.is_null()
                && !v.is_string()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Mounts[{j}].{field}): expected string"
                ));
            }
        }
        if let Some(rw) = mobj.get("RW")
            && !rw.is_null()
            && !rw.is_boolean()
        {
            return Err(format!(
                "Podman returned malformed JSON inventory ({label}[{idx}].Mounts[{j}].RW): expected boolean"
            ));
        }
    }
    Ok(())
}

fn validate_podman_record(
    kind: PodmanInventoryKind,
    label: &str,
    idx: usize,
    val: &serde_json::Value,
) -> Result<(), String> {
    let Some(obj) = val.as_object() else {
        return Err(format!(
            "Podman returned malformed JSON inventory ({label}[{idx}]): expected JSON object"
        ));
    };
    match kind {
        PodmanInventoryKind::Containers => {
            let id_val = obj.get("Id").or_else(|| obj.get("ID"));
            if !id_val
                .and_then(|v| v.as_str())
                .is_some_and(|s| normalize_podman_hex_id(s).is_some())
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}]): missing or invalid canonical hex Id"
                ));
            }
            validate_opt_string(obj, "State", label, idx)?;
            validate_opt_string(obj, "Status", label, idx)?;
            validate_opt_string(obj, "ImageID", label, idx)?;
            validate_opt_string(obj, "ImageId", label, idx)?;
            for img_key in ["ImageID", "ImageId"] {
                if let Some(s) = obj.get(img_key).and_then(|v| v.as_str())
                    && !s.trim().is_empty()
                    && normalize_podman_hex_id(s).is_none()
                {
                    return Err(format!(
                        "Podman returned malformed JSON inventory ({label}[{idx}].{img_key}): invalid canonical hex ImageID"
                    ));
                }
            }
            validate_opt_string_array(obj, "Names", label, idx, true)?;
            if let Some(names_val) = obj.get("Names") {
                match names_val {
                    serde_json::Value::String(s) if !is_valid_podman_container_name(s) => {
                        return Err(format!(
                            "Podman returned malformed JSON inventory ({label}[{idx}].Names): invalid container name"
                        ));
                    }
                    serde_json::Value::Array(arr) => {
                        for n in arr {
                            if let Some(s) = n.as_str()
                                && !is_valid_podman_container_name(s)
                            {
                                return Err(format!(
                                    "Podman returned malformed JSON inventory ({label}[{idx}].Names): invalid container name"
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            validate_opt_labels(obj, label, idx)?;
            validate_container_mounts(obj, label, idx)?;
        }
        PodmanInventoryKind::Volumes => {
            if !obj
                .get("Name")
                .and_then(|v| v.as_str())
                .is_some_and(is_valid_podman_volume_name)
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}]): missing or invalid volume Name"
                ));
            }
            if let Some(a) = obj.get("Anonymous")
                && !a.is_boolean()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Anonymous): expected boolean"
                ));
            }
            if let Some(mc) = obj.get("MountCount")
                && !mc.is_u64()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].MountCount): expected unsigned integer"
                ));
            }
            validate_opt_string(obj, "Mountpoint", label, idx)?;
            validate_opt_labels(obj, label, idx)?;
        }
        PodmanInventoryKind::Images => {
            let id_val = obj.get("Id").or_else(|| obj.get("ID"));
            if !id_val
                .and_then(|v| v.as_str())
                .is_some_and(|s| normalize_podman_hex_id(s).is_some())
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}]): missing or invalid canonical hex Id"
                ));
            }
            if let Some(sz) = obj.get("Size")
                && !sz.is_u64()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Size): expected unsigned integer"
                ));
            }
            if let Some(vsz) = obj.get("VirtualSize")
                && !vsz.is_u64()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].VirtualSize): expected unsigned integer"
                ));
            }
            if let Some(cr) = obj.get("Created")
                && !cr.is_null()
                && !cr.is_i64()
                && !cr.is_string()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Created): expected integer or string"
                ));
            }
            if let Some(d) = obj.get("Dangling")
                && !d.is_boolean()
            {
                return Err(format!(
                    "Podman returned malformed JSON inventory ({label}[{idx}].Dangling): expected boolean"
                ));
            }
            validate_opt_string_array(obj, "Names", label, idx, false)?;
            validate_opt_string_array(obj, "RepoTags", label, idx, false)?;
            validate_opt_labels(obj, label, idx)?;
        }
    }
    Ok(())
}

/// Strictly parse and schema-validate Podman `--format json` array inventories (R5-07 / R6-06).
/// ONLY valid JSON `[]` or `null` represents a legitimate empty inventory; empty/whitespace-only
/// stdout, malformed JSON, wrong root types, or records missing required fields / with wrong field
/// types fail closed before planning or mutation!
pub fn parse_podman_json_inventory(
    kind: PodmanInventoryKind,
    label: &str,
    raw: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "Podman returned malformed JSON inventory ({label}): empty stdout (expected [] or null)"
        ));
    }
    let val: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Podman returned malformed JSON inventory ({label}): {e}"))?;
    match val {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                validate_podman_record(kind, label, idx, item)?;
            }
            Ok(items)
        }
        _ => Err(format!(
            "Podman returned malformed JSON inventory ({label}): expected JSON array or null"
        )),
    }
}

pub fn task_cleanup_podman(ctx: &RunContext) -> TaskResult {
    let podman = ctx.podman_bin();
    if !system_bin_exists(podman) {
        return TaskResult::new(
            "clean-podman",
            "cleanup-safe",
            "Podman images, containers & volumes",
            Status::Skipped,
        )
        .with_note("podman not installed");
    }
    let tier = ctx.args.effective_cleanup();
    let level = tier.as_str();
    let layer = format!("cleanup-{level}");
    let rank = tier.rank();
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    // Budgeted probes: honors `--workers 1` serially via `ctx.io_join` and shared `ctx.budget` (R2-13)
    let ((ps_p, vol_p), (dang_vol_p, (dang_imgs_p, all_imgs_p))) = ctx.io_join(
        || {
            ctx.io_join(
                || ctx.run(&[podman, "ps", "-a", "--format", "json"], 30.0),
                || ctx.run(&[podman, "volume", "ls", "--format", "json"], 30.0),
            )
        },
        || {
            ctx.io_join(
                || {
                    ctx.run(
                        &[
                            podman,
                            "volume",
                            "ls",
                            "--filter",
                            "dangling=true",
                            "--format",
                            "{{.Name}}",
                        ],
                        30.0,
                    )
                },
                || {
                    ctx.io_join(
                        || {
                            ctx.run(
                                &[podman, "images", "-a", "--filter", "dangling=true", "-q"],
                                30.0,
                            )
                        },
                        || ctx.run(&[podman, "images", "-a", "--format", "json"], 30.0),
                    )
                },
            )
        },
    );

    for (label, out) in [
        ("podman ps", &ps_p),
        ("podman volume ls", &vol_p),
        ("podman volume ls --filter dangling=true", &dang_vol_p),
        ("podman images --filter dangling=true", &dang_imgs_p),
        ("podman images -a", &all_imgs_p),
    ] {
        if out.code != 0 || out.truncated {
            let detail = if out.truncated {
                format!("{label} output truncated")
            } else {
                format!("{label} failed: {}", snip(&out.stderr, 160))
            };
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    }
    let containers = match parse_podman_json_inventory(
        PodmanInventoryKind::Containers,
        "podman ps",
        &ps_p.stdout,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    };
    let volumes = match parse_podman_json_inventory(
        PodmanInventoryKind::Volumes,
        "podman volume ls",
        &vol_p.stdout,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    };
    let dangling_vols = match parse_podman_quiet_volume_names(
        "podman volume ls --filter dangling=true",
        &dang_vol_p.stdout,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    };
    let dang_imgs = match parse_podman_quiet_hex_ids(
        "podman images --filter dangling=true",
        &dang_imgs_p.stdout,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    };
    let all_imgs = match parse_podman_json_inventory(
        PodmanInventoryKind::Images,
        "podman images -a",
        &all_imgs_p.stdout,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
    };

    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let age_cutoff = (now_s - ctx.args.podman_image_age * 86400.0) as i64;

    // Compute true per-tier plans in-memory from this single query pass (R2-11 + R18-10)
    let plans_res: Result<(PodmanPlan, PodmanPlan, PodmanPlan), String> = (|| {
        let plan_safe = select_podman_targets(
            &containers,
            &volumes,
            &dangling_vols,
            &dang_imgs,
            &all_imgs,
            1,
            age_cutoff,
        )?;
        let plan_deep = select_podman_targets(
            &containers,
            &volumes,
            &dangling_vols,
            &dang_imgs,
            &all_imgs,
            2,
            age_cutoff,
        )?;
        let plan_aggr = select_podman_targets(
            &containers,
            &volumes,
            &dangling_vols,
            &dang_imgs,
            &all_imgs,
            3,
            age_cutoff,
        )?;
        Ok((plan_safe, plan_deep, plan_aggr))
    })();
    let (plan_safe, plan_deep, plan_aggr) = match plans_res {
        Ok(plans) => plans,
        Err(detail) => {
            if ctx.dry_run {
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Deferred,
                )
                .with_defer_reason(detail.clone())
                .with_note(detail);
            }
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(format!("{detail}; aborting cleanup before mutation"));
        }
    };
    ctx.set_podman_tier_breakdown(PodmanTierBreakdown {
        safe_est_bytes: plan_safe.est_bytes,
        safe_items: plan_safe.item_count,
        safe_unknown_size_items: plan_safe.unknown_size_items,
        deep_est_bytes: plan_deep.est_bytes,
        deep_items: plan_deep.item_count,
        deep_unknown_size_items: plan_deep.unknown_size_items,
        aggressive_est_bytes: plan_aggr.est_bytes,
        aggressive_items: plan_aggr.item_count,
        aggressive_unknown_size_items: plan_aggr.unknown_size_items,
    });
    let plan = match rank {
        0 | 1 => plan_safe,
        2 => plan_deep,
        _ => plan_aggr,
    };

    if ctx.dry_run {
        notes.push(format!(
            "Labeled ephemeral exited containers to remove: {} (protected: {})",
            plan.ephemeral_cids.len(),
            plan.protected_container_count
        ));
        notes.push(format!(
            "Dangling images/layers to prune: {}",
            plan.dang_imgs.len()
        ));
        notes.push(format!(
            "Unused anonymous (64-hex) volumes to remove: {} (size unknown; named volumes protected)",
            plan.anon_dangling_vols.len()
        ));
        if rank >= 2 {
            let scope_lbl = if rank >= 3 {
                "ALL unused tagged images & build cache (image prune -af)"
            } else {
                "Unused CI/aged tagged images"
            };
            notes.push(format!(
                "[tier={level}] {scope_lbl}: {}",
                plan.deep_img_ids.len()
            ));
        }
        let any_work = plan.item_count > 0;
        let mut tr = TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            if any_work {
                Status::Available
            } else {
                Status::UpToDate
            },
        )
        .with_estimated(plan.est_bytes)
        .with_notes(notes);
        if plan.item_count > 0 {
            tr = tr.with_item_count(plan.item_count);
            if plan.est_bytes == 0 {
                tr = tr
                    .with_before_after("-", format!("{} item(s) (size unknown)", plan.item_count));
            }
        }
        if plan.unknown_size_items > 0 {
            tr = tr.with_unknown_size_items(plan.unknown_size_items);
        }
        return tr;
    }

    // R18-11: Return immediately on no-op Safe/Deep cleanups without calling global `sync()`!
    if rank <= 2
        && plan.ephemeral_cids.is_empty()
        && plan.dang_imgs.is_empty()
        && plan.deep_img_ids.is_empty()
        && plan.anon_dangling_vols.is_empty()
    {
        return TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            Status::UpToDate,
        )
        .with_note("Podman storage already clean");
    }

    let avail_before = statvfs("/")
        .map(|s| s.f_bavail.saturating_mul(s.f_frsize))
        .unwrap_or(0);

    // AC-SEC-10 + R2-06 + R7-03 + R8-02 + R18-10 + R19-11 + R20-07: Phase 1 — Validate global
    // normalized ID uniqueness BEFORE chunking into 50-ID inspect batches, then complete batched
    // pre-mutation JSON re-inspection across ALL batches BEFORE ANY destructive command executes!
    let ensure_global_unique_ids = |label: &str, ids: &[String]| -> Result<(), String> {
        let mut seen = HashSet::with_capacity(ids.len());
        for raw in ids {
            let Some(norm) = normalize_podman_hex_id(raw) else {
                return Err(format!(
                    "podman {label} requested invalid canonical hex ID: {raw}"
                ));
            };
            if !seen.insert(norm.clone()) {
                return Err(format!(
                    "podman {label} requested duplicate normalized ID across batches: {norm}"
                ));
            }
        }
        Ok(())
    };
    for (label, ids) in [
        ("container inspect", &plan.ephemeral_cids),
        ("dangling image inspect", &plan.dang_imgs),
        ("image inspect", &plan.deep_img_ids),
    ] {
        if let Err(detail) = ensure_global_unique_ids(label, ids) {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(format!("{detail}; aborting cleanup before mutation"));
        }
    }

    let mut verified_cids = Vec::with_capacity(plan.ephemeral_cids.len());
    for (chunk_idx, chunk) in plan
        .ephemeral_cids
        .chunks(PODMAN_INSPECT_BATCH_SIZE)
        .enumerate()
    {
        if ctx.is_cancelled() {
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error("clean-podman cancelled during container inspect");
        }
        let chunk_vec: Vec<String> = chunk.to_vec();
        let mut insp_argv = vec![podman, "container", "inspect", "--format", "json", "--"];
        insp_argv.extend(chunk_vec.iter().map(String::as_str));
        let insp = ctx.run(&insp_argv, 30.0);
        if insp.code != 0 || insp.truncated {
            let detail = if insp.truncated {
                format!(
                    "podman container inspect batch {} output truncated; aborting cleanup before mutation",
                    chunk_idx + 1
                )
            } else {
                format!(
                    "podman container inspect batch {} failed: {}; aborting cleanup before mutation",
                    chunk_idx + 1,
                    snip(&insp.stderr, 120)
                )
            };
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
        match validate_container_reinspect_json(&insp.stdout, &chunk_vec) {
            Ok(v) => verified_cids.extend(v),
            Err(detail) => {
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error(format!("{detail}; aborting cleanup before mutation"));
            }
        }
    }

    let mut verified_dang_imgs =
        Vec::with_capacity(if rank <= 2 { plan.dang_imgs.len() } else { 0 });
    if rank <= 2 {
        for (chunk_idx, chunk) in plan.dang_imgs.chunks(PODMAN_INSPECT_BATCH_SIZE).enumerate() {
            if ctx.is_cancelled() {
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error("clean-podman cancelled during dangling image inspect");
            }
            let chunk_vec: Vec<String> = chunk.to_vec();
            let mut dang_argv = vec![podman, "image", "inspect", "--format", "json", "--"];
            dang_argv.extend(chunk_vec.iter().map(String::as_str));
            let dang_insp = ctx.run(&dang_argv, 30.0);
            if dang_insp.code != 0 || dang_insp.truncated {
                let detail = if dang_insp.truncated {
                    format!(
                        "podman dangling image inspect batch {} output truncated; aborting cleanup before mutation",
                        chunk_idx + 1
                    )
                } else {
                    format!(
                        "podman dangling image inspect batch {} failed: {}; aborting cleanup before mutation",
                        chunk_idx + 1,
                        snip(&dang_insp.stderr, 120)
                    )
                };
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error(detail);
            }
            match validate_dangling_image_reinspect_json(
                &dang_insp.stdout,
                &chunk_vec,
                &plan.protected_images,
            ) {
                Ok(v) => verified_dang_imgs.extend(v),
                Err(detail) => {
                    return TaskResult::new(
                        "clean-podman",
                        &layer,
                        "Podman images, containers & volumes",
                        Status::Failed,
                    )
                    .with_error(format!("{detail}; aborting cleanup before mutation"));
                }
            }
        }
    }

    let mut verified_deep_imgs = Vec::with_capacity(if rank == 2 {
        plan.deep_img_ids.len()
    } else {
        0
    });
    if rank == 2 {
        for (chunk_idx, chunk) in plan
            .deep_img_ids
            .chunks(PODMAN_INSPECT_BATCH_SIZE)
            .enumerate()
        {
            if ctx.is_cancelled() {
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error("clean-podman cancelled during image inspect");
            }
            let chunk_vec: Vec<String> = chunk.to_vec();
            let mut img_argv = vec![podman, "image", "inspect", "--format", "json", "--"];
            img_argv.extend(chunk_vec.iter().map(String::as_str));
            let img_insp = ctx.run(&img_argv, 30.0);
            if img_insp.code != 0 || img_insp.truncated {
                let detail = if img_insp.truncated {
                    format!(
                        "podman image inspect batch {} output truncated; aborting cleanup before mutation",
                        chunk_idx + 1
                    )
                } else {
                    format!(
                        "podman image inspect batch {} failed: {}; aborting cleanup before mutation",
                        chunk_idx + 1,
                        snip(&img_insp.stderr, 120)
                    )
                };
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error(detail);
            }
            match validate_image_reinspect_json(
                &img_insp.stdout,
                &chunk_vec,
                age_cutoff,
                &plan.protected_images,
            ) {
                Ok(v) => verified_deep_imgs.extend(v),
                Err(detail) => {
                    return TaskResult::new(
                        "clean-podman",
                        &layer,
                        "Podman images, containers & volumes",
                        Status::Failed,
                    )
                    .with_error(format!("{detail}; aborting cleanup before mutation"));
                }
            }
        }
    }

    let verified_vols: Vec<String> = if !plan.anon_dangling_vols.is_empty() {
        let re_dang = ctx.run(
            &[
                podman,
                "volume",
                "ls",
                "--filter",
                "dangling=true",
                "--format",
                "json",
            ],
            30.0,
        );
        if re_dang.code != 0 || re_dang.truncated {
            let detail = format!(
                "podman volume re-check failed: {}; aborting cleanup before mutation",
                if re_dang.truncated {
                    "output truncated".to_string()
                } else {
                    snip(&re_dang.stderr, 120)
                }
            );
            return TaskResult::new(
                "clean-podman",
                &layer,
                "Podman images, containers & volumes",
                Status::Failed,
            )
            .with_error(detail);
        }
        match validate_volume_reinspect_json(&re_dang.stdout, &plan.anon_dangling_vols) {
            Ok(v) => v,
            Err(detail) => {
                return TaskResult::new(
                    "clean-podman",
                    &layer,
                    "Podman images, containers & volumes",
                    Status::Failed,
                )
                .with_error(format!("{detail}; aborting cleanup before mutation"));
            }
        }
    } else {
        Vec::new()
    };

    // Phase 2 — All inventories & pre-mutation re-inspections validated; execute cleanup safely!
    let mut did_mutate = false;
    if !verified_cids.is_empty() && !ctx.is_cancelled() {
        did_mutate = true;
        let mut argv = vec![podman, "rm", "--"];
        argv.extend(verified_cids.iter().map(String::as_str));
        let r = ctx.run(&argv, 120.0);
        if r.code != 0 {
            errors.push(format!("podman rm failed: {}", snip(&r.stderr, 120)));
        } else {
            notes.push(format!(
                "Removed {} labeled ephemeral exited container(s)",
                verified_cids.len()
            ));
        }
    }

    if rank <= 2 && !verified_dang_imgs.is_empty() && !ctx.is_cancelled() {
        // R18-10 + R19-03: Safe & Deep Clean remove ONLY verified dangling image IDs via per-chunk
        // live `image inspect` + ID-bound `podman rmi --no-prune -- <id>...` (NEVER unpinned
        // `image prune -f` and NEVER auto-pruning uninspected parent images!).
        let mut removed_dang = 0usize;
        for (chunk_idx, chunk) in verified_dang_imgs
            .chunks(PODMAN_INSPECT_BATCH_SIZE)
            .enumerate()
        {
            if ctx.is_cancelled() {
                errors.push("clean-podman cancelled".to_string());
                break;
            }
            let chunk_vec: Vec<String> = chunk.to_vec();
            let mut dang_argv = vec![podman, "image", "inspect", "--format", "json", "--"];
            dang_argv.extend(chunk_vec.iter().map(String::as_str));
            let dang_insp = ctx.run(&dang_argv, 30.0);
            if dang_insp.code != 0 || dang_insp.truncated {
                errors.push(format!(
                    "podman dangling image inspect failed before batch {}: {}",
                    chunk_idx + 1,
                    if dang_insp.truncated {
                        "output truncated".to_string()
                    } else {
                        snip(&dang_insp.stderr, 120)
                    }
                ));
                break;
            }
            if let Err(detail) = validate_dangling_image_reinspect_json(
                &dang_insp.stdout,
                &chunk_vec,
                &plan.protected_images,
            ) {
                errors.push(format!(
                    "dangling batch {} aborted: {detail}",
                    chunk_idx + 1
                ));
                break;
            }
            if ctx.is_cancelled() {
                errors.push("clean-podman cancelled".to_string());
                break;
            }
            did_mutate = true;
            let mut argv = vec![podman, "rmi", "--no-prune", "--"];
            argv.extend(chunk_vec.iter().map(String::as_str));
            let r = ctx.run(&argv, 300.0);
            if r.code != 0 {
                errors.push(format!(
                    "podman dangling rmi failed (rc={}): {}",
                    r.code,
                    snip(&r.stderr, 140)
                ));
            } else {
                removed_dang = removed_dang.saturating_add(chunk_vec.len());
            }
        }
        if removed_dang > 0 {
            notes.push(format!("Removed {removed_dang} dangling image/layer(s)"));
        }
    }
    if rank == 2 && !verified_deep_imgs.is_empty() && !ctx.is_cancelled() {
        // Deep Clean removes ONLY verified eligible CI/aged image IDs (NEVER broad `builder prune -af`
        // or unpinned `image prune -f` / `image prune -af`), passing `--no-prune` (R19-03) and
        // unconditionally re-validating live `RepoTags` + `Created` immediately before EVERY
        // `podman rmi` chunk — including chunk 0 after container/dangling mutations (R9-03/R10-03/R18-10),
        // aggregating ALL `rmi` errors, and counting ONLY confirmed successful removals (R9-06)!
        let mut removed_imgs = 0usize;
        for (chunk_idx, chunk) in verified_deep_imgs
            .chunks(PODMAN_INSPECT_BATCH_SIZE)
            .enumerate()
        {
            if ctx.is_cancelled() {
                errors.push("clean-podman cancelled".to_string());
                break;
            }
            let chunk_vec: Vec<String> = chunk.to_vec();
            let mut img_argv = vec![podman, "image", "inspect", "--format", "json", "--"];
            img_argv.extend(chunk_vec.iter().map(String::as_str));
            let img_insp = ctx.run(&img_argv, 30.0);
            if img_insp.code != 0 || img_insp.truncated {
                errors.push(format!(
                    "podman image inspect failed before batch {}: {}",
                    chunk_idx + 1,
                    if img_insp.truncated {
                        "output truncated".to_string()
                    } else {
                        snip(&img_insp.stderr, 120)
                    }
                ));
                break;
            }
            if let Err(detail) = validate_image_reinspect_json(
                &img_insp.stdout,
                &chunk_vec,
                age_cutoff,
                &plan.protected_images,
            ) {
                errors.push(format!("batch {} aborted: {detail}", chunk_idx + 1));
                break;
            }
            if ctx.is_cancelled() {
                errors.push("clean-podman cancelled".to_string());
                break;
            }
            did_mutate = true;
            let mut argv = vec![podman, "rmi", "--no-prune", "--"];
            argv.extend(chunk_vec.iter().map(String::as_str));
            let r = ctx.run(&argv, 300.0);
            if r.code != 0 {
                errors.push(format!(
                    "podman rmi failed (rc={}): {}",
                    r.code,
                    snip(&r.stderr, 140)
                ));
            } else {
                removed_imgs = removed_imgs.saturating_add(chunk_vec.len());
            }
        }
        if removed_imgs > 0 {
            notes.push(format!(
                "Cleaned unused CI/aged tagged images ({removed_imgs} removed)"
            ));
        }
    } else if rank >= 3 && !ctx.is_cancelled() {
        // Broad unused tagged image + build-cache pruning is strictly reserved for Aggressive Clean.
        did_mutate = true;
        let r = ctx.run(&[podman, "image", "prune", "-af"], 600.0);
        if r.code != 0 {
            errors.push(format!(
                "podman image prune -af failed: {}",
                snip(&r.stderr, 120)
            ));
        } else {
            notes.push(
                "Pruned all unused tagged & dangling images (protected container images kept)"
                    .to_string(),
            );
        }
    }

    if !verified_vols.is_empty() && !ctx.is_cancelled() {
        let mut removed_vols = 0usize;
        for chunk in verified_vols.chunks(50) {
            if ctx.is_cancelled() {
                errors.push("clean-podman cancelled".to_string());
                break;
            }
            did_mutate = true;
            let mut argv = vec![podman, "volume", "rm", "--"];
            argv.extend(chunk.iter().map(String::as_str));
            let r_v = ctx.run(&argv, 180.0);
            if r_v.code != 0 {
                errors.push(format!(
                    "podman volume rm failed: {}",
                    snip(&r_v.stderr, 120)
                ));
            } else {
                removed_vols = removed_vols.saturating_add(chunk.len());
            }
        }
        if removed_vols > 0 {
            notes.push(format!("Removed {removed_vols} unused anonymous volume(s)"));
        }
    }

    let reclaimed = if did_mutate {
        ctx.sync_filesystems();
        let avail_after = statvfs("/")
            .map(|s| s.f_bavail.saturating_mul(s.f_frsize))
            .unwrap_or(0);
        avail_after.saturating_sub(avail_before)
    } else {
        0
    };

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            Status::Failed,
        )
        .with_reclaimed(reclaimed)
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let has_notes = !notes.is_empty();
    TaskResult::new(
        "clean-podman",
        &layer,
        "Podman images, containers & volumes",
        if has_notes {
            Status::Cleaned
        } else {
            Status::UpToDate
        },
    )
    .with_reclaimed(reclaimed)
    .with_notes(if has_notes {
        notes
    } else {
        vec!["Podman storage already clean".to_string()]
    })
}
