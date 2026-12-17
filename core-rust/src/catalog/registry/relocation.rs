use super::*;
use crate::catalog::local::relocate::{Plan, code};
use std::result::Result as StdResult;

struct Job {
    actor: String,
    session: String,
    action: String,
    key: String,
    destination: PathBuf,
    confirmation: Option<String>,
    prior: Value,
    library: Arc<Local>,
}

impl Registry {
    async fn destination(
        self: &Arc<Self>,
        state: Arc<State>,
        library: &Local,
        key: &str,
    ) -> Result<PathBuf> {
        let target = match key {
            "current" => library.root(),
            "configured" => library.configured.clone(),
            _ => self
                .choices(state.clone())
                .await?
                .into_iter()
                .find(|(k, _)| k == key)
                .map(|(_, path)| path)
                .ok_or_else(blocked)?,
        };
        if target!=library.configured && !self.policy.folders.allowed(&target)
            || !target.canonicalize().is_ok_and(|v|v==target) || !target.is_dir()
            || state.catalog.sources.iter().any(|s|s.id!=library.id &&
                matches!(&s.driver,Driver::Local(l) if l.root().starts_with(&target)||target.starts_with(l.root()))) {
            return Err(blocked());
        }
        Ok(target)
    }

    pub async fn relocate(
        self: &Arc<Self>,
        session: String,
        actor: String,
        body: Value,
    ) -> Result<Value> {
        let _guard = self
            .writer
            .try_lock()
            .map_err(|_| ApiError::new(409, "SOURCE_BUSY"))?;
        let state = self.snapshot();
        if body["revision"] != state.revision {
            return Err(conflict());
        }
        let source = body["source"]
            .as_str()
            .filter(|s| valid_source(s))
            .ok_or_else(invalid)?;
        let action = body["action"]
            .as_str()
            .filter(|s| matches!(*s, "prepare" | "preview" | "apply" | "cancel"))
            .ok_or_else(invalid)?;
        if body.as_object().is_none_or(|o| {
            o.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "revision" | "action" | "source" | "folder" | "confirmation"
                )
            })
        }) {
            return Err(invalid());
        }
        let Some(Driver::Local(library)) = state.item(source)?.source.as_ref().map(|s| &s.driver)
        else {
            return Err(blocked());
        };
        let library = library.clone();
        let key = body["folder"].as_str().unwrap_or("current");
        if !matches!(key, "current" | "configured")
            && (key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()))
            || matches!(action, "prepare" | "cancel") && key != "current"
            || body.get("folder").is_some() && !body["folder"].is_string()
        {
            return Err(invalid());
        }
        let confirmation = body["confirmation"].as_str().map(String::from);
        if action == "apply" && library.status()["relocation"]["preview"]["folder"] != key {
            return Err(ApiError::new(409, "RELOCATION_CHANGED"));
        }
        let destination = self.destination(state.clone(), &library, key).await?;
        if self.uploads.pending_for(&library) {
            return Err(ApiError::new(409, "UPLOAD_BUSY"));
        }
        let prior = library
            .begin_move(action, confirmation.as_deref())
            .map_err(|e| ApiError::new(409, e))?;
        let job = Job {
            actor,
            session,
            action: action.into(),
            key: key.into(),
            destination,
            confirmation,
            prior: prior.clone(),
            library: library.clone(),
        };
        let registry = self.clone();
        tokio::spawn(async move {
            let _slot = library.move_slot().await;
            let response = registry.run_relocation(job).await;
            library.finish_move(prior, response);
        });
        Ok(json!({"accepted":true,"source":source}))
    }

    async fn run_relocation(self: &Arc<Self>, job: Job) -> StdResult<Value, &'static str> {
        const FAILED: &str = "RELOCATION_UNAVAILABLE";
        let library = job.library.clone();
        let source = library.id.clone();
        let action = job.action;
        let result = if matches!(action.as_str(), "prepare" | "cancel") {
            let cancel = action == "cancel";
            tokio::task::spawn_blocking(move || library.prepare_move(cancel))
                .await
                .map_err(|_| FAILED)?
                .map_err(code)?
        } else {
            let destination = job.destination.clone();
            let key = job.key.clone();
            let before = job.prior.clone();
            let plan: Plan =
                tokio::task::spawn_blocking(move || library.plan_move(destination, &key, &before))
                    .await
                    .map_err(|_| FAILED)?
                    .map_err(code)?;
            // Hashing does not hold the settings lock. Before publication,
            // recheck authorization, the live instance and the folder choice.
            let _guard = self.writer.lock().await;
            let state = self.snapshot();
            let library = job.library;
            if !state
                .catalog
                .sources
                .iter()
                .any(|s| matches!(&s.driver,Driver::Local(l) if Arc::ptr_eq(l,&library)))
                || self
                    .destination(state, &library, &job.key)
                    .await
                    .ok()
                    .as_ref()
                    != Some(&job.destination)
            {
                return Err("RELOCATION_CHANGED");
            }
            self.manager_valid(job.session)
                .await
                .map_err(|_| "ACCESS_DENIED")?;
            tokio::task::spawn_blocking(move || {
                library.check_plan(plan, job.prior, job.confirmation)
            })
            .await
            .map_err(|_| FAILED)?
            .map_err(code)?
        };
        let _ = self
            .store
            .call(move |c| {
                c.execute(
                    "INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?,?)",
                    params![db::now(), job.actor, format!("relocation-{action}"), source],
                )?;
                Ok(())
            })
            .await;
        Ok(result)
    }
}
