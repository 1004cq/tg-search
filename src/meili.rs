use crate::catalog::{KINDS, PAGE};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Method, StatusCode,
    blocking::{Client, RequestBuilder},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    thread::sleep,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Meili {
    client: Client,
    base: String,
    key: String,
    pub index: String,
}

#[derive(Deserialize)]
struct SearchResponse {
    hits: Vec<Match>,
}
#[derive(Deserialize)]
struct Match {
    id: i64,
}

impl Meili {
    pub fn from_env() -> Result<Option<Self>> {
        let url = env::var("MEILI_URL").unwrap_or_default();
        if url.trim().is_empty() {
            return Ok(None);
        }
        let key = env::var("MEILI_MASTER_KEY").context("请配置 MEILI_MASTER_KEY")?;
        Self::new(&url, key, "tg_resources".into()).map(Some)
    }

    pub fn new(url: &str, key: String, index: String) -> Result<Self> {
        ensure!(!key.is_empty(), "MEILI_MASTER_KEY 不能为空");
        let url = reqwest::Url::parse(url)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "MEILI_URL 无效"
        );
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(1))
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base: url.as_str().trim_end_matches('/').to_string(),
            key,
            index,
        })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}/{}", self.base, path))
            .bearer_auth(&self.key)
    }

    pub fn exists(&self) -> Result<bool> {
        let res = self
            .request(Method::GET, &format!("indexes/{}", self.index))
            .send()?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        res.error_for_status()?;
        Ok(true)
    }

    // A 202 response only queues a task. Acknowledge the outbox after completion.
    fn task(&self, req: RequestBuilder) -> Result<()> {
        let task: Value = req.send()?.error_for_status()?.json()?;
        let uid = task["taskUid"]
            .as_u64()
            .context("缺少 Meilisearch 任务 ID")?;
        let start = Instant::now();
        loop {
            let state: Value = self
                .request(Method::GET, &format!("tasks/{uid}"))
                .send()?
                .error_for_status()?
                .json()?;
            match state["status"].as_str() {
                Some("succeeded") => return Ok(()),
                Some("enqueued" | "processing") => {}
                _ => bail!("Meilisearch 任务 {uid} 失败：{}", state["error"]["code"]),
            }
            ensure!(
                start.elapsed() < Duration::from_secs(60),
                "Meilisearch 任务 {uid} 超时"
            );
            sleep(Duration::from_millis(100));
        }
    }

    pub fn configure(&self, missing: bool) -> Result<()> {
        if missing {
            self.task(
                self.request(Method::POST, "indexes")
                    .json(&json!({"uid":self.index,"primaryKey":"id"})),
            )?;
        }
        let settings: Value = serde_json::from_str(include_str!("../search-settings.json"))?;
        self.task(
            self.request(Method::PATCH, &format!("indexes/{}/settings", self.index))
                .json(&settings),
        )
    }

    pub fn apply(&self, docs: &[Value], deletes: &[i64]) -> Result<()> {
        let path = format!("indexes/{}/documents", self.index);
        if !docs.is_empty() {
            self.task(self.request(Method::POST, &path).json(docs))?;
        }
        if !deletes.is_empty() {
            self.task(
                self.request(Method::POST, &format!("{path}/delete-batch"))
                    .json(deletes),
            )?;
        }
        Ok(())
    }

    pub fn search(&self, query: &str, kind: usize, page: usize) -> Result<Vec<i64>> {
        let mut data = json!({"q":query,"offset":PAGE*page,"limit":PAGE+1,
            "matchingStrategy":"all","attributesToRetrieve":["id"],"locales":["cmn","eng"]});
        if kind != 0 {
            data["filter"] = json!(format!("kind = '{}'", KINDS[kind]));
        }
        let response: SearchResponse = self
            .request(Method::POST, &format!("indexes/{}/search", self.index))
            .timeout(Duration::from_millis(850))
            .json(&data)
            .send()?
            .error_for_status()?
            .json()?;
        Ok(response.hits.into_iter().map(|h| h.id).collect())
    }

    #[cfg(test)]
    pub fn drop_test_index(&self) -> Result<()> {
        ensure!(self.index.starts_with("tg_test_"), "仅允许删除测试索引");
        self.task(self.request(Method::DELETE, &format!("indexes/{}", self.index)))
    }
}
