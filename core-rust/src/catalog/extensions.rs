use super::{Access, Catalog, Driver, Remote, remote::EXTENSIONS};
use crate::{
    auth::digest,
    error::{ApiError, Result},
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Endpoint {
    pub id: String,
    pub name: String,
    pub binding: String,
    pub(crate) remote: bool,
}
impl Catalog {
    pub(crate) fn endpoints(&self, access: &Access) -> Vec<Endpoint> {
        self.sources
            .iter()
            .filter(|s| access.allows(&s.id))
            .map(|source| Endpoint {
                id: source.id.clone(),
                name: source.name.clone(),
                remote: matches!(source.driver, Driver::Http(_)),
                binding: match &source.driver {
                    Driver::Local(_) => digest(&format!("local:{}", source.id)),
                    Driver::Http(r) => r.binding(),
                },
            })
            .collect()
    }
    fn checked(&self, endpoint: &Endpoint, access: &Access) -> Result<&Arc<Remote>> {
        let s = self.source(&endpoint.id, access)?;
        match &s.driver {
            Driver::Http(r) if r.binding() == endpoint.binding && s.stream_access.active() => Ok(r),
            _ => Err(ApiError::missing()),
        }
    }
    pub(crate) async fn extensions(&self, endpoint: &Endpoint) -> Result<Vec<&'static str>> {
        if !endpoint.remote {
            return Ok(vec![]);
        }
        let raw = self
            .checked(endpoint, &Access::default())?
            .capabilities(false)
            .await?;
        Ok(EXTENSIONS.into_iter().filter(|k| raw[*k] == true).collect())
    }
    pub(crate) async fn extension(
        &self,
        endpoint: &Endpoint,
        access: &Access,
        op: &str,
        data: &Value,
    ) -> Result<Value> {
        let r = self.checked(endpoint, access)?;
        if op != "imports" {
            let id = data["track"].as_str().ok_or_else(ApiError::missing)?;
            if crate::library::reference(id)? != endpoint.id {
                return Err(ApiError::missing());
            }
            self.detail("tracks", id, access).await?;
        }
        let mut reply = r.invoke(op, data).await?;
        access.clean_results(&mut reply);
        if op == "metadata" && !access.permitted_track(&reply["song"]) {
            return Err(ApiError::missing());
        }
        Ok(reply)
    }
    pub(crate) async fn order(
        &self,
        endpoint: &Endpoint,
        id: &str,
        kind: &str,
        song: &Value,
        poll: bool,
    ) -> Result<Value> {
        self.checked(endpoint, &Access::default())?
            .order(id, kind, song, poll)
            .await
    }
}
