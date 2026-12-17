//! Read-only resource metrics on the owner's music node. Only numeric totals
//! leave this process, never device names, network addresses or host paths.
use serde_json::{Value, json};
use std::fs;

fn cpu(text: &str) -> Option<Value> {
    let mut row = text.lines().next()?.split_whitespace();
    if row.next()? != "cpu" {
        return None;
    }
    let v = row
        .take(8)
        .map(|s| s.parse::<u64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    let idle = v
        .get(3)?
        .checked_add(v.get(4).copied().unwrap_or_default())?;
    Some(json!({"total":v.into_iter().sum::<u64>(),"idle":idle}))
}
fn memory(text: &str) -> Option<Value> {
    let bytes = |key: &str| {
        text.lines()
            .find(|line| line.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    let total = bytes("MemTotal:")?;
    let available = bytes("MemAvailable:")?;
    Some(json!({"total":total,"used":total.saturating_sub(available)}))
}
fn network(text: &str) -> Option<Value> {
    let mut bytes = [0u64; 2];
    let mut found = false;
    for line in text.lines() {
        let Some((name, data)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == "lo" {
            continue;
        }
        let mut cols = data.split_whitespace();
        bytes[0] = bytes[0].saturating_add(cols.next()?.parse().ok()?);
        bytes[1] = bytes[1].saturating_add(cols.nth(7)?.parse().ok()?);
        found = true;
    }
    found.then(|| json!({"rx":bytes[0],"tx":bytes[1]}))
}
fn storage() -> Option<Value> {
    let s = rustix::fs::statvfs(crate::db::data_path()).ok()?;
    let block = s.f_frsize as u64;
    let total = s.f_blocks.saturating_mul(block);
    let free = s.f_bavail.saturating_mul(block);
    Some(json!({"total":total,"used":total.saturating_sub(free),"available":free}))
}
pub(super) fn metrics() -> Value {
    let read = |path| fs::read_to_string(path).ok();
    json!({"cpu":read("/proc/stat").as_deref().and_then(cpu),
        "memory":read("/proc/meminfo").as_deref().and_then(memory),
        "network":read("/proc/net/dev").as_deref().and_then(network),
        "disk":storage(),"at":crate::db::now(),"version":env!("CARGO_PKG_VERSION"),"buildId":env!("DOUBLEMUSIC_BUILD_ID")})
}

#[cfg(test)]
mod tests {
    #[test]
    fn sums_only_physical_counters_and_ignores_missing_metrics() {
        assert_eq!(super::cpu("cpu  10 5 1 36 2 0 0 1 0").unwrap()["idle"], 38);
        assert_eq!(
            super::network("lo: 60 0 0 0 0 0 0 0 98\neth0: 101 0 0 0 0 0 0 0 222").unwrap()["tx"],
            222
        );
        assert_eq!(
            super::memory("MemAvailable: 4 kB\nMemTotal: 16 kB").unwrap()["used"],
            12288
        );
        assert!(super::cpu("error").is_none());
    }
}

use super::{App, Backend};
use crate::{db, error::Result};
use rusqlite::{Connection, params};
use std::{
    collections::{BTreeSet, HashSet},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

type Issues = BTreeSet<(String, String)>;

fn low_space(total: u64, free: u64) -> bool {
    total > 0
        && (free < 512 * 1024 * 1024
            || (free < 20 * 1024 * 1024 * 1024 && free.saturating_mul(20) < total))
}
fn volumes(folders: Vec<(String, std::path::PathBuf)>) -> Issues {
    let mut issues = Issues::new();
    let mut mounted = HashSet::new();
    let mut check = |id: String, path: &Path| {
        let Some(meta) = fs::symlink_metadata(path).ok().filter(|m| m.is_dir()) else {
            issues.insert(("storage_unavailable".into(), id));
            return;
        };
        if !mounted.insert(meta.dev()) {
            return;
        }
        let Ok(vol) = rustix::fs::statvfs(path) else {
            issues.insert(("storage_unavailable".into(), id));
            return;
        };
        let block = vol.f_frsize;
        if low_space(
            vol.f_blocks.saturating_mul(block),
            vol.f_bavail.saturating_mul(block),
        ) {
            issues.insert(("storage_low".into(), id));
        }
    };
    check(String::new(), &crate::db::data_path());
    for (id, path) in folders {
        check(id, &path)
    }
    issues
}

fn reconcile(c: &mut Connection, mut issues: Issues, now: i64) -> Result<()> {
    let bad_copy:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM maintenance WHERE failure IS NOT NULL AND failure<>'') OR EXISTS(SELECT 1 FROM managed_snapshots WHERE verified=0)",[],|r|r.get(0))?;
    if bad_copy {
        issues.insert(("backup_failed".into(), String::new()));
    }
    let open = c
        .prepare_cached("SELECT kind,target FROM node_incidents WHERE resolved IS NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Issues>>()?;
    if issues == open {
        return Ok(());
    }
    db::transaction(c, |c| {
        for (kind, target) in open.difference(&issues) {
            c.execute("UPDATE node_incidents SET resolved=? WHERE kind=? AND target=? AND resolved IS NULL",
                params![now,kind,target])?;
        }
        for (kind, target) in issues.difference(&open) {
            c.execute(
                "INSERT INTO node_incidents(kind,target,opened) VALUES (?,?,?)",
                params![kind, target, now],
            )?;
        }
        c.execute("DELETE FROM node_incidents WHERE resolved IS NOT NULL AND id NOT IN(
            SELECT id FROM node_incidents WHERE resolved IS NOT NULL ORDER BY resolved DESC,id DESC LIMIT 100)",[])?;
        Ok(())
    })
}
pub(super) fn recent(c: &mut Connection) -> Result<Value> {
    Ok(json!(db::rows(
        c,
        "SELECT id,kind,target,opened,resolved FROM node_incidents
        WHERE resolved IS NULL OR resolved>=? ORDER BY resolved IS NULL DESC,id DESC LIMIT 100",
        [db::now() - 7 * 86_400_000]
    )?))
}

/// A single low-frequency sampler for all listeners. No additional HTTP
/// probes are sent to modules, the gateway or any third-party services.
pub(super) fn monitor(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let mut previous = Issues::new();
        loop {
            let Some(state) = weak.upgrade() else { break };
            let Backend::Native(registry) = &state.backend else {
                break;
            };
            let live = registry.live();
            let folders = live.monitored_folders();
            let Ok(mut issues) = tokio::task::spawn_blocking(move || volumes(folders)).await else {
                break;
            };
            let scan = live.status(false, false);
            if let Some(libraries) = scan["libraries"].as_object() {
                for (id, library) in libraries {
                    if library["relocation"]["frozen"] != true && library["error"].is_string() {
                        issues.insert(("scan_failed".into(), id.clone()));
                    }
                }
            }
            let mut observed = Issues::new();
            for entry in live.module_health().as_array().into_iter().flatten() {
                if entry["available"] == false
                    && let Some(id) = entry["id"].as_str()
                {
                    observed.insert(("module_unavailable".into(), id.into()));
                }
            }
            // Two consecutive samples prevent a momentary plugin restart from
            // warning everyone. HTTP errors are aggregated without request data.
            issues.extend(observed.intersection(&previous).cloned());
            previous = observed;
            if state.failures.swap(0, Ordering::Relaxed) >= 5 {
                issues.insert(("server_errors".into(), String::new()));
            }
            let _ = state
                .store
                .call(move |c| reconcile(c, issues, db::now()))
                .await;
            drop(state);
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

#[cfg(test)]
mod incident_tests {
    use super::*;
    #[test]
    fn small_disks_and_large_low_percent_volumes() {
        let gib = 1024 * 1024 * 1024;
        assert!(low_space(100 * gib, 4 * gib));
        assert!(low_space(gib, gib / 4));
        assert!(!low_space(100 * gib, 6 * gib));
        assert!(!low_space(2000 * gib, 30 * gib));
        assert!(!low_space(0, 0));
    }
    #[test]
    fn events_are_deduplicated_resolved_and_bounded() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE maintenance (failure TEXT);CREATE TABLE managed_snapshots(verified INTEGER);
            CREATE TABLE node_incidents(id INTEGER PRIMARY KEY,kind TEXT,target TEXT,opened INTEGER,resolved INTEGER);").unwrap();
        let now = db::now();
        let mut issues = Issues::new();
        issues.insert(("scan_failed".into(), "local".into()));
        reconcile(&mut db, issues.clone(), now).unwrap();
        reconcile(&mut db, issues.clone(), now + 1).unwrap();
        let first = recent(&mut db).unwrap();
        assert_eq!(first.as_array().unwrap().len(), 1);
        assert!(first[0]["resolved"].is_null());
        reconcile(&mut db, Issues::new(), now + 2).unwrap();
        assert_eq!(recent(&mut db).unwrap()[0]["resolved"], now + 2);
        for i in 0..130 {
            reconcile(&mut db, issues.clone(), now + 3 + i).unwrap();
            reconcile(&mut db, Issues::new(), now + 4 + i).unwrap();
        }
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM node_incidents", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            100
        );
    }
}
