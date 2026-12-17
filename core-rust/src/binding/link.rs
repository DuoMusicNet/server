//! Server side of the optional directory. Every online session is bound to
//! an independently checked local grant. Direct accounts never call the hub.
use super::{denied, failure, opaque, required, secret, trusted_origin, uuid};
use crate::{
    auth::{Auth, User, digest},
    catalog::Access,
    db::{Store, now, one, rows, transaction},
    error::{ApiError, Result},
    server::{ServerName, body, methods},
};
use axum::{
    Json,
    extract::Request,
    http::{Method, header},
    response::{IntoResponse, Response},
};
use duomusic_protocol::LEASE_TIME;
use futures_util::StreamExt;
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;

fn ensure_member(c: &rusqlite::Connection, issuer: &str, subject: &str) -> Result<()> {
    let identity = one(
        c,
        "SELECT user_id,managed FROM external_identities WHERE issuer=? AND subject=?",
        params![issuer, subject],
    )?;
    match identity {
        // A former owner must explicitly resolve the identity first; an
        // invitation can never inherit a local administrator's privileges.
        Some(link) if link["managed"] != 1 => return Err(ApiError::new(409, "IDENTITY_CONFLICT")),
        Some(_) => {}
        None => {
            let user = uuid::Uuid::new_v4().to_string();
            let alias = format!("member-{}", uuid::Uuid::new_v4().simple());
            c.execute(
                "INSERT INTO users (id,username,hash,role) VALUES(?,?,'!online','user')",
                params![user, alias],
            )?;
            c.execute(
                "INSERT INTO external_identities VALUES(?,?,?,1)",
                params![issuer, subject, user],
            )?;
        }
    }
    Ok(())
}

pub struct Link {
    pub hub: String,
    pub web: String,
    origin: String,
    name: Arc<ServerName>,
    store: Store,
    sources: Option<Arc<crate::catalog::Registry>>,
    http: reqwest::Client,
    // Serialization is limited to membership operations. Catalog, Connect,
    // local login and audio never wait behind a directory request.
    write: Mutex<()>,
    last_ok: AtomicI64,
}
struct Binding {
    secret: String,
    state: String,
    owner: String,
}

impl Link {
    pub async fn open(
        store: Store,
        public: &str,
        name: Arc<ServerName>,
        sources: Option<Arc<crate::catalog::Registry>>,
    ) -> std::result::Result<Option<Arc<Self>>, Box<dyn std::error::Error>> {
        let Some(configured) = std::env::var("ACCOUNTS_ORIGIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
        else {
            store
                .call(|c| {
                    c.execute(
                        "DELETE FROM sessions WHERE digest IN (SELECT digest FROM linked_sessions)",
                        [],
                    )?;
                    Ok(())
                })
                .await
                .map_err(|e| e.message)?;
            return Ok(None);
        };
        let hub = trusted_origin(&configured).map_err(|e| e.message)?;
        let web = super::web_origin(&hub).map_err(|e| e.message)?;
        let origin = trusted_origin(public).map_err(|e| e.message)?;
        if origin == hub || origin == web {
            return Err("The directory and music service require separate origins".into());
        }
        let mut transport = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(6));
        // A private LAN may use its own certificate authority. This trust
        // anchor is scoped to the configured directory's HTTPS transport.
        if let Some(file) = std::env::var_os("ACCOUNTS_CA_FILE").filter(|p| !p.is_empty()) {
            let pem = std::fs::read(file)?;
            let roots = reqwest::Certificate::from_pem_bundle(&pem)?;
            if roots.is_empty() {
                return Err("ACCOUNTS_CA_FILE has no PEM certificate".into());
            }
            for cert in roots {
                transport = transport.add_root_certificate(cert);
            }
        }
        let link = Arc::new(Self {
            hub,
            web,
            origin,
            name,
            store,
            sources,
            http: transport.build()?,
            write: Mutex::new(()),
            last_ok: AtomicI64::new(0),
        });
        link.binding().await.map_err(|e| e.message)?;
        let weak = Arc::downgrade(&link);
        tokio::spawn(async move {
            let mut failed = false;
            let mut wait = 10;
            loop {
                let Some(link) = weak.upgrade() else { break };
                match link.synchronize().await {
                    Ok(()) => {
                        if failed {
                            eprintln!("Accounts synchronization resumed");
                        }
                        failed = false;
                        wait = 10;
                    }
                    Err(e) => {
                        if !failed {
                            eprintln!(
                                "Accounts synchronization paused ({}). Retrying automatically.",
                                e.code
                            );
                        }
                        failed = true;
                        wait = (wait * 2).min(60);
                    }
                }
                drop(link);
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
        });
        Ok(Some(link))
    }
    async fn binding(&self) -> Result<Option<Binding>> {
        let hub = self.hub.clone();
        let origin = self.origin.clone();
        self.store
            .call(move |c| {
                let Some(b) = one(
                    c,
                    "SELECT issuer,origin,secret,owner,state FROM instance_link WHERE singleton=1",
                    [],
                )?
                else {
                    return Ok(None);
                };
                if b["issuer"] != hub || b["origin"] != origin {
                    return Err(ApiError::new(
                        409,
                        "Unlink the current server before changing its accounts or public origin.",
                    ));
                }
                Ok(Some(Binding {
                    secret: required(&b, "secret")?.into(),
                    state: required(&b, "state")?.into(),
                    owner: required(&b, "owner")?.into(),
                }))
            })
            .await
    }
    async fn request(&self, key: &str, action: &str, mut b: Value) -> Result<Value> {
        b["origin"] = json!(self.origin);
        b["serverId"] = json!(&*self.store.server_id);
        b["name"] = json!(self.name.current());
        let res = self
            .http
            .post(format!("{}/v1/nodes/{action}", self.hub))
            .bearer_auth(key)
            .json(&b)
            .send()
            .await
            .map_err(|_| failure())?;
        let status = res.status();
        let mut bytes = Vec::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let part = chunk.map_err(|_| failure())?;
            if bytes.len() + part.len() > 256 * 1024 {
                return Err(failure());
            }
            bytes.extend_from_slice(&part);
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| failure())?;
        if !status.is_success() {
            let code = v["error"]
                .as_str()
                .filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
                .unwrap_or("ACCOUNTS_UNAVAILABLE");
            if status.is_client_error() {
                return Err(ApiError::new(status.as_u16(), code));
            }
            return Err(failure());
        }
        if !v.is_object() {
            return Err(failure());
        }
        self.last_ok.store(now(), Ordering::Release);
        Ok(v)
    }
    async fn relay_binding(&self, owner: Option<&str>) -> Result<Binding> {
        let binding = self
            .binding()
            .await?
            .filter(|b| b.state == "active")
            .ok_or_else(|| ApiError::new(409, "NOT_LINKED"))?;
        if owner.is_some_and(|id| id != binding.owner) {
            return Err(denied());
        }
        Ok(binding)
    }
    pub async fn relay_info(&self, owner: &str) -> Result<(Value, String)> {
        let binding = self.relay_binding(Some(owner)).await?;
        let info = self
            .request(&binding.secret, "relay-info", json!({}))
            .await?;
        let pin = digest(&binding.secret);
        if info["available"] == true
            && !crate::relay::validate_endpoint(
                required(&info, "origin")?,
                &self.hub,
                &self.store.server_id,
                &pin,
            )
        {
            return Err(ApiError::new(409, "RELAY_ORIGIN_CHANGED"));
        }
        Ok((info, pin))
    }
    pub async fn open_relay(&self, endpoint: &str, pin: &str) -> Result<reqwest::Response> {
        let binding = self.relay_binding(None).await?;
        if digest(&binding.secret) != pin
            || !crate::relay::validate_endpoint(endpoint, &self.hub, &self.store.server_id, pin)
        {
            return Err(ApiError::new(409, "RELAY_ORIGIN_CHANGED"));
        }
        let response = self
            .http
            .get(format!("{}/v1/nodes/relay", self.hub))
            .version(reqwest::Version::HTTP_11)
            .bearer_auth(&binding.secret)
            .header("connection", "upgrade")
            .header("upgrade", crate::relay::PROTOCOL)
            .header("x-doublemusic-id", self.store.server_id.as_ref())
            .header("x-doublemusic-endpoint", endpoint)
            .send()
            .await
            .map_err(|_| failure())?;
        if response.status() != 101
            || response
                .headers()
                .get("upgrade")
                .is_none_or(|v| v != crate::relay::PROTOCOL)
        {
            return Err(ApiError::new(503, "RELAY_UPGRADE_FAILED"));
        }
        Ok(response)
    }
    pub async fn linked(&self) -> bool {
        self.binding()
            .await
            .is_ok_and(|b| b.is_some_and(|b| b.state == "active"))
    }
    async fn synchronize(&self) -> Result<()> {
        let _lock = self.write.lock().await;
        let Some(binding) = self.binding().await? else {
            return Ok(());
        };
        if binding.state == "active" {
            self.sync(&binding).await?;
        } else if binding.state == "unlinking" {
            self.finish_unlink(&binding).await?;
        }
        Ok(())
    }
    async fn sync(&self, binding: &Binding) -> Result<()> {
        let snapshot = self
            .store
            .call(|c| {
                c.execute("DELETE FROM sessions WHERE expires_at<=?", [now()])?;
                let mut active = vec![];
                let mut revoked = vec![];
                for row in rows(c, "SELECT id,state FROM local_grants", [])? {
                    if row["state"] == "revoked" {
                        revoked.push(row["id"].clone())
                    } else {
                        active.push(row["id"].clone())
                    }
                }
                let leases = rows(c, "SELECT lease FROM linked_sessions", [])?
                    .into_iter()
                    .map(|r| r["lease"].clone())
                    .collect::<Vec<_>>();
                Ok(json!({"grants":active,"revoked":revoked,"leases":leases}))
            })
            .await?;
        let reply = match self.request(&binding.secret, "sync", snapshot).await {
            Err(e) if e.status == 403 && e.code == "ACCESS_DENIED" => {
                // An explicit rejection by our directory is different from a network outage.
                self.store.call(|c|{
                    c.execute("DELETE FROM sessions WHERE digest IN (SELECT digest FROM linked_sessions)",[])?;
                    Ok(())
                }).await?;
                return Err(e);
            }
            result => result?,
        };
        let members = reply["members"]
            .as_array()
            .filter(|v| !v.is_empty() && v.len() <= 256)
            .ok_or_else(failure)?;
        let mut grants = Vec::with_capacity(members.len());
        let mut aliases = Vec::new();
        let mut active = Vec::new();
        let mut redeemed = Vec::new();
        let issuer = self.hub.clone();
        for member in members {
            let id = uuid(required(member, "id")?)?;
            match required(member, "state")? {
                "active" => active.push(id),
                "accepted" | "pending" => {}
                _ => return Err(failure()),
            }
            if member["state"] == "active"
                && let Some(subject) = member["subject"].as_str()
            {
                redeemed.push((id.to_owned(), uuid(subject)?.to_owned()));
            }
            if let Some(name) = member.get("username") {
                let name = name
                    .as_str()
                    .filter(|v| crate::auth::valid_username(v, 1))
                    .ok_or_else(failure)?;
                aliases.push((id.to_owned(), name.to_owned()));
            }
            grants.push(id);
        }
        let leases = reply["leases"]
            .as_array()
            .filter(|v| {
                v.len() <= 2048
                    && v.iter()
                        .all(|l| l.as_str().is_some_and(|id| uuid(id).is_ok()))
            })
            .ok_or_else(failure)?;
        let grants = json!(grants).to_string();
        let active = json!(active).to_string();
        let leases = Value::Array(leases.clone()).to_string();
        self.store.call(move |c| {
            transaction(c,|c|{
                c.execute("DELETE FROM local_grants WHERE id NOT IN (SELECT value FROM json_each(?))",[grants])?;
                for (grant,subject) in redeemed {
                    if one(c,"SELECT 1 FROM local_grants WHERE id=?1 AND subject=('link:' || ?1) AND state='pending' AND role='member'",[&grant])?.is_none(){continue}
                    if let Err(e)=ensure_member(c,&issuer,&subject){
                        if e.code!="IDENTITY_CONFLICT"{return Err(e)}
                        c.execute("UPDATE local_grants SET state='revoked' WHERE id=?",[grant])?;
                        continue
                    }
                    c.execute("UPDATE local_grants SET subject=? WHERE id=?",params![subject,grant])?;
                }
                c.execute("UPDATE local_grants SET state='active' WHERE state='pending' AND id IN (SELECT value FROM json_each(?))",[active])?;
                if !aliases.is_empty(){
                    let mut update=c.prepare_cached("UPDATE local_grants SET username=?1 WHERE id=?2 AND username!=?1")?;
                    for (id,name) in aliases {update.execute(params![name,id])?;}
                }
                // Reconcile all leases in two statements, independently of client count.
                c.execute("DELETE FROM sessions WHERE digest IN (
                    SELECT digest FROM linked_sessions WHERE lease NOT IN (SELECT value FROM json_each(?)))",[leases])?;
                let ts=now();
                c.execute("UPDATE sessions AS s SET expires_at=min(?1,l.expires_at)
                    FROM linked_sessions AS l WHERE s.digest=l.digest AND s.expires_at>?2
                    AND s.expires_at<?3 AND s.expires_at<l.expires_at",
                    params![ts+LEASE_TIME,ts,ts+LEASE_TIME-30000])?;
                Ok(())
            })
        }).await
    }
    async fn finish_unlink(&self, binding: &Binding) -> Result<()> {
        match self.request(&binding.secret, "unlink", json!({})).await {
            Ok(_) => {}
            Err(e) if e.status == 403 => {}
            Err(e) => return Err(e),
        }
        self.store
            .call(|c| {
                c.execute("DELETE FROM instance_link", [])?;
                Ok(())
            })
            .await
    }
    pub async fn exchange(
        &self,
        auth: &Auth,
        connect: &crate::connect::Connect,
        req: Request,
        destination: &str,
    ) -> Result<Response> {
        methods(req.method(), &["POST"])?;
        let headers = req.headers().clone();
        let b = body(req, 4096).await?;
        let code = required(&b, "code")?;
        if !opaque(code) || b["serverId"] != self.store.server_id.as_ref() {
            return Err(denied());
        }
        let browser = match b["transport"].as_str() {
            Some("cookie") => true,
            Some("bearer") => false,
            _ => return Err(ApiError::invalid("Choose a session transport.")),
        };
        let _lock = self.write.lock().await;
        let binding = self
            .binding()
            .await?
            .filter(|b| b.state == "active")
            .ok_or_else(denied)?;
        let grant = self
            .request(
                &binding.secret,
                "redeem",
                json!({"code":code,"verifier":b["verifier"],"destination":destination}),
            )
            .await?;
        let grant_id = uuid(required(&grant, "grantId")?)?.to_owned();
        let subject = uuid(required(&grant, "subject")?)?.to_owned();
        let lease = uuid(required(&grant, "lease")?)?.to_owned();
        let until = grant["sessionExpiresAt"]
            .as_i64()
            .filter(|ts| *ts > now())
            .ok_or_else(denied)?
            .min(now() + crate::auth::TTL);
        let token = secret();
        let hash = digest(&token);
        let relayed = auth.relayed;
        let direct = auth.direct_origin.clone();
        let hub = self.hub.clone();
        let server_id = self.store.server_id.clone();
        let queue = grant["queue"].clone();
        let mut v=self.store.call(move |c|transaction(c,|c|{
            let row=one(c,"SELECT g.username,g.access,i.user_id,u.role FROM local_grants g
                JOIN external_identities i ON i.subject=g.subject AND i.issuer=? JOIN users u ON u.id=i.user_id
                WHERE g.id=? AND g.subject=? AND g.state IN ('active','pending')",params![hub,grant_id,subject])?.ok_or_else(denied)?;
            let id=required(&row,"user_id")?;
            c.execute("UPDATE local_grants SET state='active' WHERE id=? AND state='pending'",[&grant_id])?;
            let ts=now();
            c.execute("DELETE FROM sessions WHERE expires_at<=?",[ts])?;
            if c.query_row("SELECT count(*) FROM linked_sessions",[],|r|r.get::<_,usize>(0))?>=2048{return Err(ApiError::limit())}
            c.execute("DELETE FROM sessions WHERE digest IN (SELECT digest FROM linked_sessions WHERE grant_id=? ORDER BY rowid DESC LIMIT -1 OFFSET 49)",[&grant_id])?;
            c.execute("INSERT INTO sessions VALUES (?,?,?,?)",params![hash,id,until.min(ts+LEASE_TIME),ts])?;
            c.execute("INSERT INTO linked_sessions VALUES(?,?,?,?)",params![hash,grant_id,lease,until])?;
            if browser && let Some(device)=queue["device"].as_str().filter(|s|s.len()==64&&s.bytes().all(|b|b.is_ascii_hexdigit())) {
                if queue["enabled"]==1 {
                    c.execute("INSERT INTO browser_players VALUES(?,?)",params![hash,device])?;
                }else {
                    c.execute("DELETE FROM browser_queues WHERE grant_id=? AND device=?",params![grant_id,device])?;
                    c.execute("DELETE FROM browser_players WHERE device=? AND digest IN (SELECT digest FROM linked_sessions WHERE grant_id=?)",params![device,grant_id])?;
                }
            }
            if relayed {
                if one(c,"SELECT 1 FROM relay_settings WHERE singleton=1",[])?.is_none(){return Err(denied())}
                c.execute("INSERT INTO relay_sessions VALUES(?)",[&hash])?;
                if let Some(origin)=direct {
                    c.execute("INSERT INTO direct_sessions VALUES(?,?)",params![hash,&*origin])?;
                }
            }
            let access:Access=serde_json::from_str(required(&row,"access")?).map_err(|_|denied())?;
            // A non-secret namespace for a paused queue only. New membership
            // or permissions create a different namespace on every device.
            let queue_scope=digest(&json!(["queue-v1",hub,&*server_id,id,grant_id,access]).to_string());
            Ok(json!({"user":{"id":id,"username":row["username"],"role":row["role"]},"access":access,
                "session":{"method":"online","queueScope":queue_scope,"expiresAt":until,"verifiedUntil":until.min(ts+LEASE_TIME)}}))
        })).await?;
        v["serverId"] = json!(&*self.store.server_id);
        if let Some(uid) = v["user"]["id"].as_str() {
            v["playbackMode"] = json!(connect.playback_mode(uid).await);
            v["playbackResume"] = json!(true);
        }
        if !browser {
            v["session"]["token"] = json!(token);
            v["session"]["tokenType"] = json!("Bearer");
        }
        let mut response = Json(v).into_response();
        if browser {
            response.headers_mut().insert(
                header::SET_COOKIE,
                auth.cookie(&headers, &token, until).parse().unwrap(),
            );
        }
        Ok(response)
    }

    async fn start(&self, user: &User) -> Result<Value> {
        let key = secret();
        let pending = self.request(&key, "link", json!({})).await?;
        let until = pending["expiresAt"].as_i64().ok_or_else(failure)?;
        let hub = self.hub.clone();
        let origin = self.origin.clone();
        let owner = user.id.clone();
        self.store
            .call(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO instance_link VALUES(1,?,?,?,?,'pending',?)",
                    params![hub, origin, key, owner, until],
                )?;
                Ok(())
            })
            .await?;
        Ok(
            json!({"code":pending["code"],"expiresAt":until,"accountsOrigin":self.hub,"serverId":&*self.store.server_id}),
        )
    }
    async fn confirm(&self, binding: &Binding, b: &Value) -> Result<Value> {
        let owner = required(b, "owner")?;
        let sub = uuid(required(b, "subject")?)?;
        let result = self
            .request(
                &binding.secret,
                "confirm",
                json!({"owner":owner,"subject":sub}),
            )
            .await?;
        if result["username"] != owner || result["subject"] != sub {
            return Err(denied());
        }
        let owner_id = binding.owner.clone();
        let issuer = self.hub.clone();
        let grant = uuid(required(&result, "grantId")?)?.to_owned();
        let name = owner.to_owned();
        let subject = sub.to_owned();
        self.store.call(move|c|transaction(c,|c|{
            if let Some(identity)=one(c,"SELECT user_id FROM external_identities WHERE issuer=? AND subject=?",params![issuer,subject])?
              && identity["user_id"]!=owner_id{return Err(ApiError::new(409,"IDENTITY_CONFLICT"))}
            c.execute("INSERT OR IGNORE INTO external_identities VALUES(?,?,?,0)",params![issuer,subject,owner_id])?;
            if one(c,"SELECT 1 FROM external_identities WHERE issuer=? AND subject=? AND user_id=?",params![issuer,subject,owner_id])?.is_none(){return Err(ApiError::new(409,"IDENTITY_CONFLICT"))}
            c.execute("INSERT INTO local_grants VALUES(?,?,?,'owner',?,'active',0)",params![grant,subject,name,json!(Access::default()).to_string()])?;
            c.execute("UPDATE instance_link SET state='active',expires_at=0",[])?;
            Ok(json!({"linked":true,"username":name}))
        })).await
    }

    fn access(&self, b: &Value) -> Result<Access> {
        let active = self.sources.as_ref().ok_or_else(denied)?.live().ids();
        let mut sources = b["sources"]
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 16)
            .ok_or_else(|| ApiError::invalid("Select a library."))?
            .iter()
            .map(|s| {
                s.as_str()
                    .filter(|id| active.iter().any(|v| v == id))
                    .map(String::from)
                    .ok_or_else(|| ApiError::invalid("Unknown source."))
            })
            .collect::<Result<Vec<_>>>()?;
        sources.sort();
        sources.dedup();
        let flag = |name: &str| {
            b.get(name).map_or(Ok(false), |v| {
                v.as_bool()
                    .ok_or_else(|| ApiError::invalid("Invalid permission."))
            })
        };
        Ok(Access {
            sources: Some(sources),
            connect: flag("connect")?,
            clean_only: flag("cleanOnly")?,
            download: flag("download")?,
            transcode: flag("transcode")?,
            online: true,
        })
    }
    async fn invite(&self, binding: &Binding, b: &Value) -> Result<Value> {
        let private = b["link"] == true;
        let name = if private {
            "enlace-privado".to_owned()
        } else {
            required(b, "username")?.trim().to_owned()
        };
        if !crate::auth::valid_username(&name, 4) {
            return Err(ApiError::invalid("Choose a DuoMusic username."));
        }
        let access = self.access(b)?;
        self.sync(binding).await?;
        let grant = uuid::Uuid::new_v4().to_string();
        let invitation = self
            .request(
                &binding.secret,
                if private { "invite-link" } else { "invite" },
                json!({"grantId":grant,"username":name}),
            )
            .await?;
        let subject = if private {
            if !opaque(required(&invitation, "code")?) {
                return Err(failure());
            }
            format!("link:{grant}")
        } else {
            uuid(required(&invitation, "subject")?)?.to_owned()
        };
        let expires = invitation["expiresAt"].as_i64().ok_or_else(failure)?;
        let issuer = self.hub.clone();
        let grant_id = grant.clone();
        let saved = self
            .store
            .call(move |c| {
                transaction(c, |c| {
                    if !private {
                        ensure_member(c, &issuer, &subject)?;
                    }
                    c.execute(
                        "INSERT INTO local_grants VALUES(?,?,?,'member',?,'pending',?)",
                        params![grant_id, subject, name, json!(access).to_string(), expires],
                    )?;
                    Ok(())
                })
            })
            .await;
        if let Err(e) = saved {
            let _ = self
                .request(&binding.secret, "revoke", json!({"grantId":grant}))
                .await;
            return Err(e);
        }
        Ok(invitation)
    }
    async fn revoke(&self, binding: &Binding, id: &str) -> Result<Value> {
        let grant = uuid(id)?.to_owned();
        self.store
            .call(move |c| {
                transaction(c, |c| {
                    if c.execute(
                        "UPDATE local_grants SET state='revoked' WHERE id=? AND role='member'",
                        [&grant],
                    )? == 0
                    {
                        return Err(ApiError::missing());
                    }
                    Ok(())
                })
            })
            .await?;
        // Local access is stopped first. A failed delivery is retried next sync.
        Ok(json!({"revoked":true,"synced":self.sync(binding).await.is_ok()}))
    }

    pub async fn admin(&self, user: &User, req: Request) -> Result<Response> {
        if user.role != "admin" {
            return Err(ApiError::new(403, "ADMIN_REQUIRED"));
        }
        let route = req
            .uri()
            .path()
            .trim_start_matches("/api/v1/admin/")
            .to_owned();
        let method = req.method().clone();
        // A slow upload must not monopolize the lock used by lease renewal.
        let payload = match (route.as_str(), &method) {
            ("link/start" | "link/sync", &Method::POST) | ("link", &Method::DELETE) => {
                body(req, 1024).await?
            }
            ("link/confirm", &Method::POST) => body(req, 2048).await?,
            ("invitations", &Method::POST) => body(req, 8192).await?,
            (path, &Method::PATCH) if path.starts_with("members/") => body(req, 8192).await?,
            _ => Value::Null,
        };
        let _lock = self.write.lock().await;
        let binding = self.binding().await?;
        if route == "link" && method == Method::GET {
            let mut status = json!({"accountsOrigin":self.hub,"state":binding.as_ref().map(|b|b.state.as_str()).unwrap_or("local"),
                "serverId":&*self.store.server_id,"lastSync":self.last_ok.load(Ordering::Acquire)});
            if let Some(b) = binding
                .as_ref()
                .filter(|b| b.state == "pending" && b.owner == user.id)
            {
                match self.request(&b.secret, "status", json!({})).await {
                    Ok(approval) => {
                        status["approval"] = json!({"username":approval["username"],"subject":approval["subject"],"expiresAt":approval["expiresAt"]});
                    }
                    Err(e) if e.status == 410 => status["state"] = json!("expired"),
                    Err(e) => return Err(e),
                }
            }
            return Ok(Json(status).into_response());
        }
        if route == "link/start" {
            methods(&method, &["POST"])?;
            if user.access.online {
                return Err(denied());
            }
            if binding
                .as_ref()
                .is_some_and(|b| b.state != "pending" || b.owner != user.id)
            {
                return Err(ApiError::new(409, "ALREADY_LINKED"));
            }
            return Ok(Json(self.start(user).await?).into_response());
        }
        let b = binding.ok_or_else(|| ApiError::new(409, "NOT_LINKED"))?;
        if b.owner != user.id {
            return Err(denied());
        }
        if route == "link/confirm" && b.state == "pending" && !user.access.online {
            methods(&method, &["POST"])?;
            return Ok(Json(self.confirm(&b, &payload).await?).into_response());
        }
        if route == "link" && method == Method::DELETE && !user.access.online {
            if payload["confirm"] != self.store.server_id.as_ref() {
                return Err(ApiError::new(400, "CONFIRM_REQUIRED"));
            }
            self.store
                .call(|c| {
                    transaction(c, |c| {
                        c.execute("DELETE FROM relay_settings", [])?;
                        c.execute("DELETE FROM local_grants", [])?;
                        c.execute("UPDATE instance_link SET state='unlinking'", [])?;
                        Ok(())
                    })
                })
                .await?;
            return Ok(
                Json(json!({"linked":false,"synced":self.finish_unlink(&b).await.is_ok()}))
                    .into_response(),
            );
        }
        if b.state != "active" {
            return Err(ApiError::new(409, "NOT_LINKED"));
        }
        let v = match (route.as_str(), method) {
            ("members", Method::GET) => {
                let members=self.store.call(|c|rows(c,"SELECT id,username,role,access,state,expires_at AS expiresAt,substr(subject,1,5)='link:' AS inviteLink FROM local_grants ORDER BY role DESC,username",[])).await?;
                let list = members
                    .into_iter()
                    .map(|mut member| {
                        member["access"] =
                            serde_json::from_str(member["access"].as_str().unwrap_or("{}"))
                                .unwrap_or(Value::Null);
                        member
                    })
                    .collect::<Vec<_>>();
                json!({"items":list,"lastSync":self.last_ok.load(Ordering::Acquire)})
            }
            ("link/sync", Method::POST) => {
                self.sync(&b).await?;
                json!({"ok":true})
            }
            ("invitations", Method::POST) => self.invite(&b, &payload).await?,
            (path, Method::DELETE) if path.starts_with("members/") => {
                self.revoke(&b, &path["members/".len()..]).await?
            }
            (path, Method::PATCH) if path.starts_with("members/") => {
                let grant = uuid(&path["members/".len()..])?.to_owned();
                let access = json!(self.access(&payload)?);
                self.store.call(move|c|transaction(c,|c|{
                    if c.execute("UPDATE local_grants SET access=? WHERE id=? AND role='member' AND state<>'revoked'",params![access.to_string(),grant])?==0{return Err(ApiError::missing())}
                    Ok(json!({"ok":true,"access":access}))
                })).await?
            }
            _ => return Err(ApiError::missing()),
        };
        Ok(Json(v).into_response())
    }
}
