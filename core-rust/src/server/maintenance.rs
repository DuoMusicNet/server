//! Opt-in snapshots of the music node, kept on that node, never sent to the directory.
use crate::{
    db::{Store, now, one, rows, transaction},
    error::{ApiError, Result},
    recovery,
};
use rusqlite::params;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::Mutex;

static BUSY: Mutex<()> = Mutex::const_new(());
const DAY: i64 = 86_400_000;

pub(super) fn start(store: Store) {
    tokio::spawn(async move {
        loop {
            let _ = launch(&store, "system".into(), true, None).await;
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
    });
}

async fn prune(store: &Store) -> Result<()> {
    let extra=store.call(|c|rows(c,"SELECT id,manifest_sha FROM managed_snapshots ORDER BY created DESC LIMIT 10 OFFSET 7",[])).await?;
    for row in extra {
        let id = row["id"].as_str().unwrap_or_default().to_owned();
        let server = store.server_id.clone();
        let copy = id.clone();
        if tokio::task::spawn_blocking(move || {
            recovery::rotate_snapshot(
                &copy,
                &server,
                row["manifest_sha"].as_str().unwrap_or_default(),
            )
        })
        .await
        .unwrap_or(false)
        {
            store
                .call(move |c| {
                    c.execute("DELETE FROM managed_snapshots WHERE id=?", [id])?;
                    Ok(())
                })
                .await?;
        }
    }
    Ok(())
}

async fn launch(
    store: &Store,
    actor: String,
    scheduled: bool,
    verify: Option<String>,
) -> Result<()> {
    let lease = BUSY
        .try_lock()
        .map_err(|_| ApiError::new(409, "BACKUP_BUSY"))?;
    let checking = verify.is_some();
    let id = verify.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let copy = id.clone();
    let task = store
        .call(move |c| {
            transaction(c, |c| {
                let (daily, last): (bool, i64) = c.query_row(
                    "SELECT daily,attempted FROM maintenance WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let ts = now();
                if scheduled && (!daily || ts.saturating_sub(last) < DAY) {
                    return Ok(None);
                }
                if !checking && !scheduled && ts.saturating_sub(last) < 60_000 {
                    return Err(ApiError::new(429, "BACKUP_COOLDOWN"));
                }
                let digest = if checking {
                    let row = one(
                        c,
                        "SELECT manifest_sha FROM managed_snapshots WHERE id=?",
                        [&copy],
                    )?
                    .ok_or_else(ApiError::missing)?;
                    Some(
                        row["manifest_sha"]
                            .as_str()
                            .ok_or_else(ApiError::missing)?
                            .to_owned(),
                    )
                } else {
                    c.execute("UPDATE maintenance SET attempted=? WHERE id=1", [ts])?;
                    None
                };
                Ok(Some(digest))
            })
        })
        .await?;
    let Some(digest) = task else { return Ok(()) };
    let store = store.clone();
    tokio::spawn(async move {
        let _lease = lease;
        let server = store.server_id.clone();
        let copy = id.clone();
        let checked = tokio::task::spawn_blocking(move || {
            recovery::snapshot(&copy, &server, digest.as_deref())
        })
        .await
        .ok()
        .flatten();
        let ok = checked.is_some();
        let result=store.call(move|c|transaction(c,|c|{
            let ts=now();
            let action=if let Some(file)=checked{
                c.execute("INSERT INTO managed_snapshots VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET verified=excluded.verified",params![id,file.created,file.size,ts,file.digest])?;
                if checking {"backup-verified"}else{"backup-created"}
            }else if checking {
                c.execute("UPDATE managed_snapshots SET verified=0 WHERE id=?",[&id])?;
                "backup-invalid"
            }else{"backup-failed"};
            c.execute("UPDATE maintenance SET finished=?,failure=? WHERE id=1",params![ts,(!ok).then_some(action)])?;
            c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?,?)",params![ts,actor,action,id])?;
            Ok(())
        })).await;
        if ok && result.is_ok() && !checking {
            let _ = prune(&store).await;
        }
    });
    Ok(())
}

pub(super) async fn handle(store: &Store, actor: String, change: Option<Value>) -> Result<Value> {
    if let Some(b) = change {
        match b["action"].as_str() {
            Some("check" | "install") => return upgrade(store, actor, b).await,
            Some("schedule") => {
                let daily = b["daily"]
                    .as_bool()
                    .ok_or_else(|| ApiError::invalid("Expected daily"))?;
                store.call(move|c|transaction(c,|c|{
                    c.execute("UPDATE maintenance SET daily=? WHERE id=1",[daily])?;
                    c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?, 'node')",params![now(),actor,if daily {"backup-enabled"}else{"backup-disabled"}])?;
                    Ok(())
                })).await?;
                if daily {
                    let _ = launch(store, "system".into(), true, None).await;
                }
            }
            Some("backup") => launch(store, actor, false, None).await?,
            Some("verify") => {
                let id = b["id"].as_str().ok_or_else(ApiError::missing)?.to_owned();
                launch(store, actor, false, Some(id)).await?;
            }
            _ => return Err(ApiError::invalid("Unknown maintenance action")),
        }
    }
    store.call(|c|{
        let mut v=one(c,"SELECT daily,attempted,finished,failure FROM maintenance WHERE id=1",[])?.ok_or_else(ApiError::missing)?;
        v["daily"]=json!(v["daily"]==1);
        v["updates"]=json!(supported());
        v["busy"]=json!(BUSY.try_lock().is_err());
        v["items"]=Value::Array(rows(c,"SELECT id,created,bytes,verified FROM managed_snapshots ORDER BY created DESC LIMIT 12",[])?);
        Ok(v)
    }).await
}

const UPGRADE_SOCKET: &str = "/run/duomusic-upgrade.sock";
fn supported() -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    std::fs::symlink_metadata(UPGRADE_SOCKET)
        .is_ok_and(|s| s.file_type().is_socket() && s.uid() == 0 && s.mode() & 7 == 0)
}

fn upgrade_command(b: &Value, server: &str) -> Result<String> {
    if b["action"] == "check" {
        return Ok("check\n".into());
    }
    let invalid = || ApiError::invalid("Expected the pinned server, version and release hash");
    let version = b["version"].as_str().ok_or_else(invalid)?;
    let digest = b["sha256"].as_str().ok_or_else(invalid)?;
    if b["action"] != "install"
        || b["confirm"] != server
        || version.split('.').count() != 3
        || !version
            .split('.')
            .all(|s| !s.is_empty() && s.len() <= 6 && s.bytes().all(|c| c.is_ascii_digit()))
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(invalid());
    }
    Ok(format!("install {version} {digest}\n"))
}

async fn upgrade(store: &Store, actor: String, b: Value) -> Result<Value> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };
    let command = upgrade_command(&b, &store.server_id)?;
    if !supported() {
        return Err(ApiError::new(409, "UPDATE_MANUAL"));
    }
    let _lease = BUSY
        .try_lock()
        .map_err(|_| ApiError::new(409, "BACKUP_BUSY"))?;
    let error = || ApiError::new(503, "UPDATE_NOT_VERIFIED");
    let response = tokio::time::timeout(Duration::from_secs(21), async {
        let mut channel = UnixStream::connect(UPGRADE_SOCKET).await?;
        channel.write_all(command.as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(channel.take(1024))
            .read_line(&mut line)
            .await?;
        Ok::<String, std::io::Error>(line)
    })
    .await
    .ok()
    .and_then(|v| v.ok())
    .ok_or_else(error)?;
    let v: Value = serde_json::from_str(&response).map_err(|_| error())?;
    if v["version"].as_str().is_none() || v.get("error").is_some() {
        return Err(error());
    }
    if b["action"] == "install" {
        if v["starting"] != true || v["version"] != b["version"] {
            return Err(error());
        }
        store.call(move|c|{
            c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?, 'upgrade-request',?)",params![now(),actor,b["version"].as_str()])?;
            Ok(())
        }).await?;
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    #[test]
    fn install_names_only_the_confirmed_release() {
        let mut v = super::json!({"action":"install","version":"1.11.0","sha256":"a".repeat(64),"confirm":"test"});
        assert!(super::upgrade_command(&v, "other").is_err());
        assert_eq!(
            super::upgrade_command(&v, "test").unwrap(),
            format!("install 1.11.0 {}\n", "a".repeat(64))
        );
        for value in ["1.11.0\ncheck", "1..0", "/tmp", "latest", "2.44"] {
            v["version"] = super::json!(value);
            assert!(super::upgrade_command(&v, "test").is_err())
        }
    }
}
