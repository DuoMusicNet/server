//! First-admin setup is authorized by a short-lived secret printed only to
//! the local operator who requested it. No network "first visitor wins" race.
use crate::{
    auth::{self, Auth},
    db::{self, Store, one, transaction},
    error::{ApiError, Result},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

pub async fn code(machine: bool) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let store = Store::open(&db::database_path())?;
    let code = URL_SAFE_NO_PAD.encode(auth::random::<18>());
    let hash = auth::digest(&code);
    store
        .call(move |c| {
            transaction(c, |c| {
                if one(c, "SELECT 1 FROM users LIMIT 1", [])?.is_some() {
                    return Err(ApiError::new(409, "ALREADY_CONFIGURED"));
                }
                c.execute(
                    "INSERT OR REPLACE INTO metadata VALUES('setup_code',?)",
                    [json!({"digest":hash,"until":db::now()+15*60*1000}).to_string()],
                )?;
                Ok(())
            })
        })
        .await
        .map_err(|e| e.message)?;
    if machine {
        println!("{}", json!({"code":code,"serverId":&*store.server_id}));
    } else {
        println!("{code}");
    }
    Ok(())
}
fn check(c: &Connection, hash: &str) -> Result<()> {
    let failed = || ApiError::new(403, "SETUP_CODE_REQUIRED");
    if one(c, "SELECT 1 FROM users LIMIT 1", [])?.is_some() {
        return Err(ApiError::new(409, "ALREADY_CONFIGURED"));
    }
    let data =
        one(c, "SELECT value FROM metadata WHERE key='setup_code'", [])?.ok_or_else(failed)?;
    let v: Value =
        serde_json::from_str(data["value"].as_str().ok_or_else(failed)?).map_err(|_| failed())?;
    if v["until"].as_i64().unwrap_or_default() <= db::now()
        || !bool::from(
            v["digest"]
                .as_str()
                .unwrap_or_default()
                .as_bytes()
                .ct_eq(hash.as_bytes()),
        )
    {
        return Err(failed());
    }
    Ok(())
}
pub async fn claim(auth: &Auth, b: Value) -> Result<Value> {
    let hash = auth::digest(b["code"].as_str().unwrap_or_default().trim());
    let name = b["username"].as_str().unwrap_or_default().trim().to_owned();
    if !auth::valid_username(&name, 4) {
        return Err(ApiError::invalid("Invalid username."));
    }
    let proof = hash.clone();
    auth.store.call(move |c| check(c, &proof)).await?;
    let password = auth
        .make_hash(b["password"].as_str().unwrap_or_default().into())
        .await?;
    auth.store
        .call(move |c| {
            transaction(c, |c| {
                check(c, &hash)?;
                let id = uuid::Uuid::new_v4().to_string();
                c.execute(
                    "INSERT INTO users (id,username,hash,role) VALUES(?,?,?,'admin')",
                    params![id, name, password],
                )?;
                c.execute("DELETE FROM metadata WHERE key='setup_code'", [])?;
                Ok(json!({"ok":true,"username":name}))
            })
        })
        .await
}
