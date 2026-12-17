//! Native account maintenance works even if the library is not mounted.
use crate::{
    auth,
    db::{self, Store, one, rows, transaction},
    error::ApiError,
};
use rusqlite::params;
use serde_json::json;
use std::io::Read;

const USAGE: &str = "Usage: duomusic-core user list | history | add USER [--admin] --password-stdin | passwd USER --password-stdin | revoke USER | del USER";

pub async fn user(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let Some(command) = args.first() else {
        return Err(USAGE.into());
    };
    let cmd = command.clone();
    if !matches!(
        cmd.as_str(),
        "list" | "history" | "add" | "passwd" | "revoke" | "del"
    ) {
        return Err(USAGE.into());
    }
    let username = args.get(1).cloned().unwrap_or_default();
    let read = matches!(cmd.as_str(), "list" | "history");
    if read && args.len() != 1
        || !read && !auth::valid_username(&username, if cmd == "add" { 4 } else { 1 })
    {
        return Err(USAGE.into());
    }
    let mut role = "user";
    let need_pass = matches!(cmd.as_str(), "add" | "passwd");
    let mut password_input = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--admin" if cmd == "add" => role = "admin",
            "--password-stdin" if need_pass => password_input = true,
            _ => return Err(USAGE.into()),
        }
    }
    if need_pass != password_input {
        return Err(USAGE.into());
    }
    let hash = if need_pass {
        let mut password = String::new();
        std::io::stdin().take(8193).read_to_string(&mut password)?;
        let p = password
            .strip_suffix("\r\n")
            .or_else(|| password.strip_suffix('\n'))
            .unwrap_or(&password);
        auth::hash_password(p).map_err(|e| e.message)?
    } else {
        String::new()
    };
    let store = Store::open(&db::database_path())?;
    let result = store
        .call(move |c| {
            transaction(c, |c| {
                if cmd == "history" {
                    return Ok(json!(rows(c,"SELECT at, actor, action, target FROM admin_events ORDER BY seq DESC LIMIT 100",[])?));
                }
                if cmd == "list" {
                    return Ok(json!(rows(
                        c,
                        "SELECT id,username,role FROM users ORDER BY username",
                        []
                    )?));
                }
                let target = one(c, "SELECT id FROM users WHERE username=?", [&username])?;
                if cmd == "add" {
                    if target.is_some() {
                        return Err(ApiError::new(409, "USERNAME_TAKEN"));
                    }
                    let id = uuid::Uuid::new_v4().to_string();
                    c.execute(
                        "INSERT INTO users (id,username,hash,role) VALUES(?,?,?,?)",
                        params![id, username, hash, role],
                    )?;
                    c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES(?,'CLI','user_add',?)",
                        params![db::now(), &username])?;
                    return Ok(json!({"id":id,"username":username,"role":role}));
                }
                let target = target.ok_or_else(ApiError::missing)?;
                let id = target["id"].as_str().ok_or_else(ApiError::missing)?;
                if cmd != "revoke"
                    && one(
                        c,
                        "SELECT 1 FROM external_identities WHERE user_id=? AND managed=1",
                        [id],
                    )?
                    .is_some()
                {
                    return Err(ApiError::new(409, "MANAGED_ACCOUNT"));
                }
                if cmd == "del"
                    && one(c, "SELECT 1 FROM instance_link WHERE owner=?", [id])?.is_some()
                {
                    return Err(ApiError::new(409, "LINK_OWNER"));
                }
                let n = c.execute("DELETE FROM sessions WHERE user_id=?", [id])?;
                if cmd == "passwd" {
                    c.execute("UPDATE users SET hash=? WHERE id=?", params![hash, id])?;
                }
                if cmd == "del" {
                    c.execute("DELETE FROM users WHERE id=?", [id])?;
                }
                c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES(?,'CLI',?,?)",
                    params![db::now(), format!("user_{cmd}"), &username])?;
                Ok(json!({"ok":true,"sessionsRevoked":n}))
            })
        })
        .await
        .map_err(|e| e.message)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
