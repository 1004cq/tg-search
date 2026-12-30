use crate::catalog::KINDS;
#[cfg(test)]
use crate::catalog::PAGE;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Meili {
    client: Client,
    base: String,
    key: String,
    search_key: String,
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
        let key = env::var("MEILI_WRITE_KEY")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| env::var("MEILI_MASTER_KEY").ok())
            .context("请配置 MEILI_WRITE_KEY")?;
        let mut engine = Self::new(&url, key, "tg_resources".into())?;
        if let Ok(key) = env::var("MEILI_SEARCH_KEY")
            && !key.is_empty()
        {
            engine.search_key = key;
        }
        Ok(Some(engine))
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
            search_key: key.clone(),
            key,
            index,
        })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}/{}", self.base, path))
            .bearer_auth(if path.ends_with("/search") {
                &self.search_key
            } else {
                &self.key
            })
    }

    pub async fn exists(&self) -> Result<bool> {
        let res = self
            .request(Method::GET, &format!("indexes/{}", self.index))
            .send()
            .await?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        res.error_for_status()?;
        Ok(true)
    }

    // A 202 response only queues a task. Acknowledge the outbox after completion.
    async fn task(&self, req: RequestBuilder) -> Result<()> {
        let task: Value = req.send().await?.error_for_status()?.json().await?;
        let uid = task["taskUid"]
            .as_u64()
            .context("缺少 Meilisearch 任务 ID")?;
        let start = Instant::now();
        loop {
            let state: Value = self
                .request(Method::GET, &format!("tasks/{uid}"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            match state["status"].as_str() {
                Some("succeeded") => return Ok(()),
                Some("enqueued" | "processing") => {}
                _ => bail!("Meilisearch 任务 {uid} 失败：{}", state["error"]["code"]),
            }
            ensure!(
                start.elapsed() < Duration::from_secs(60),
                "Meilisearch 任务 {uid} 超时"
            );
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    }

    pub async fn configure(&self, missing: bool, settings: &Value) -> Result<()> {
        if missing {
            self.task(
                self.request(Method::POST, "indexes")
                    .json(&json!({"uid":self.index,"primaryKey":"id"})),
            )
            .await?;
        }

        self.task(
            self.request(Method::PATCH, &format!("indexes/{}/settings", self.index))
                .json(&settings),
        )
        .await
    }

    pub async fn apply(&self, docs: &[Value], deletes: &[i64]) -> Result<()> {
        let path = format!("indexes/{}/documents", self.index);
        if !docs.is_empty() {
            self.task(self.request(Method::POST, &path).json(docs))
                .await?;
        }
        if !deletes.is_empty() {
            self.task(
                self.request(Method::POST, &format!("{path}/delete-batch"))
                    .json(deletes),
            )
            .await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn search(&self, query: &str, kind: usize, page: usize) -> Result<Vec<i64>> {
        self.candidates(query, kind, page * PAGE, PAGE + 1).await
    }
    pub async fn candidates(
        &self,
        query: &str,
        kind: usize,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let mut data = json!({"q":query,"offset":offset,"limit":limit,
            "matchingStrategy":"all","attributesToRetrieve":["id"],"locales":["cmn","eng"]});
        if kind != 0 {
            data["filter"] = json!(format!("kind = '{}'", KINDS[kind]));
        }
        let response: SearchResponse = self
            .request(Method::POST, &format!("indexes/{}/search", self.index))
            .timeout(Duration::from_millis(850))
            .json(&data)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(response.hits.into_iter().map(|h| h.id).collect())
    }

    #[cfg(test)]
    pub async fn drop_test_index(&self) -> Result<()> {
        ensure!(self.index.starts_with("tg_test_"), "仅允许删除测试索引");
        self.task(self.request(Method::DELETE, &format!("indexes/{}", self.index)))
            .await
    }
}
