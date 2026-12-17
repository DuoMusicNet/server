use super::{Access, Catalog, Driver, Local, scan};
use crate::error::{ApiError, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::Arc;
fn invalid() -> ApiError {
    ApiError::invalid("Invalid metadata correction.")
}
fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 180 && !s.chars().any(char::is_control))
        .ok_or_else(invalid)
}

impl Catalog {
    pub async fn metadata(&self, b: Value) -> Result<Value> {
        let id = text(&b, "source")?;
        let Driver::Local(local) = &self.source(id, &Access::default())?.driver else {
            return Err(ApiError::missing());
        };
        let action = text(&b, "action")?;
        if action == "browse" || action == "duplicates" {
            let dup = action == "duplicates";
            let offset = b["offset"].as_u64().unwrap_or_default().min(1_000_000);
            let name = scan::fold(b["query"].as_str().unwrap_or_default());
            if name.len() > 256 {
                return Err(invalid());
            }
            return local.read(move|c|{
                let sql=if dup{r#"WITH candidates AS (
                    SELECT i.id,i.body,i.sort_key,lower(json_extract(i.body,'$.artist')) AS ar,
                    cast(round(json_extract(i.body,'$.duration')) AS integer) AS sec FROM items i WHERE kind='tracks'),
                    matched AS (SELECT sort_key,ar,sec FROM candidates GROUP BY sort_key,ar,sec HAVING count(*)>1)
                    SELECT t.body,e.rev,e.artwork IS NOT NULL FROM candidates t JOIN matched USING(sort_key,ar,sec)
                    LEFT JOIN track_edits e ON e.id=t.id WHERE instr(t.sort_key,?1)>0 OR ?1=''
                    ORDER BY t.sort_key,ar,sec,t.id LIMIT 41 OFFSET ?2"#}else{
                    "SELECT i.body,e.rev,e.artwork IS NOT NULL FROM items i LEFT JOIN track_edits e ON e.id=i.id
                    WHERE i.kind='tracks' AND (instr(i.search_text,?1)>0 OR ?1='') ORDER BY i.sort_key,i.id LIMIT 41 OFFSET ?2"
                };
                let mut stmt=c.prepare(sql)?;
                let mut result=vec![];
                for item in stmt.query_map(params![name,offset],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,bool>(2)?)))?{
                    let (raw,rev,art)=item?;
                    let mut row:Value=serde_json::from_str(&raw).map_err(|_|invalid())?;
                    row["updated"]=json!(rev);row["customArtwork"]=json!(art);
                    result.push(row);
                }
                let more=result.len()>40;result.truncate(40);
                Ok(json!({"items":result,"more":more}))
            }).await;
        }
        if local.relocating() {
            return Err(ApiError::new(409, "LIBRARY_RELOCATING"));
        }
        let current = local.clone();
        let result = tokio::task::spawn_blocking(move || edit(&current, b))
            .await
            .map_err(|_| invalid())??;
        local.scan_after_upload();
        Ok(result)
    }
}
fn edit(local: &Local, b: Value) -> Result<Value> {
    let id = text(&b, "id")?;
    if crate::library::reference(id)? != local.id {
        return Err(invalid());
    }
    let mut c = Connection::open(&local.index)?;
    c.busy_timeout(std::time::Duration::from_secs(2))?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let old: Option<String> = tx
        .query_row(
            "SELECT e.rev FROM files f LEFT JOIN track_edits e ON e.id=f.id WHERE f.id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(ApiError::missing)?;
    if b["updated"] != json!(old) {
        return Err(ApiError::new(409, "METADATA_CHANGED"));
    }
    match text(&b, "action")? {
        "reset" => {
            tx.execute("DELETE FROM track_edits WHERE id=?", [id])?;
        }
        "save" => {
            let mut patch = json!({});
            for key in ["title", "artist", "album"] {
                patch[key] = json!(text(&b, key)?)
            }
            if let Some(year) = b["year"].as_u64() {
                if year > 9999 {
                    return Err(invalid());
                }
                patch["year"] = json!(year)
            }
            if let Some(value) = b["explicit"].as_bool() {
                patch["explicit"] = json!(value)
            }
            if let Some(genre) = b["genre"].as_str() {
                patch["genre"] = json!(genre.trim().chars().take(100).collect::<String>())
            }
            let rev = uuid::Uuid::new_v4().to_string();
            tx.execute("INSERT INTO track_edits(id,rev,patch) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET rev=excluded.rev,patch=excluded.patch",
                params![id,rev,patch.to_string()])?;
            if let Some(image) = b["image"].as_str() {
                let bytes = STANDARD.decode(image).map_err(|_| invalid())?;
                if bytes.len() > 512 * 1024 {
                    return Err(invalid());
                }
                let content = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    "image/png"
                } else if bytes.starts_with(&[255, 216, 255]) {
                    "image/jpeg"
                } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
                    "image/webp"
                } else {
                    return Err(invalid());
                };
                tx.execute(
                    "UPDATE track_edits SET artwork=?,image_type=? WHERE id=?",
                    params![bytes, content, id],
                )?;
            } else if b["resetArtwork"] == true {
                tx.execute(
                    "UPDATE track_edits SET artwork=NULL,image_type=NULL WHERE id=?",
                    [id],
                )?;
            }
        }
        _ => return Err(invalid()),
    }
    tx.execute("UPDATE files SET stamp='edit:'||id WHERE id=?", [id])?;
    tx.commit()?;
    Ok(json!({"ok":true,"scanning":true}))
}

impl Local {
    pub async fn image_override(self: &Arc<Self>, id: &str) -> Result<Option<(String, Vec<u8>)>> {
        let id = id.to_owned();
        self.read(move|c|c.query_row("SELECT image_type,artwork FROM track_edits e JOIN files f ON f.id=e.id WHERE e.id=? AND artwork IS NOT NULL",
            [&id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(Into::into)).await
    }
}
