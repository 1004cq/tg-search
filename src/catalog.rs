use crate::{
    cache::{Cache, digest},
    meili::Meili,
};
use anyhow::{Context, Result, ensure};
use opencc_fmmseg::OpenCC;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{
    PgPool, Postgres, QueryBuilder, Row,
    postgres::{PgConnectOptions, PgPoolOptions, PgRow},
};
use std::{
    collections::HashSet,
    env,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
static CC: LazyLock<OpenCC> = LazyLock::new(OpenCC::new);
pub fn simplify(text: &str) -> String {
    if text.is_ascii() {
        text.into()
    } else {
        CC.t2s(text, false)
    }
}
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub const KINDS: [&str; 10] = [
    "全部", "群组", "频道", "视频", "音乐", "电影", "新闻", "其他", "图片", "文件",
];
pub const PAGE: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub kind: String,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Hit {
    pub id: i64,
    pub resource: Resource,
}

pub fn normalize_url(raw: &str) -> Result<String> {
    let raw = raw.trim().trim_end_matches('/');
    let path = raw
        .strip_prefix("https://t.me/")
        .or_else(|| raw.strip_prefix("t.me/"))
        .or_else(|| raw.strip_prefix('@'))
        .context("需要公开 t.me 链接或 @用户名")?;
    let (name, post) = path
        .split_once('/')
        .map_or((path, None), |(a, b)| (a, Some(b)));
    let name = name.to_ascii_lowercase();
    ensure!(
        (4..=32).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphabetic()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "用户名格式有误"
    );
    let mut url = format!("https://t.me/{name}");
    if let Some(post) = post {
        let id = post.parse::<u32>().context("无效的帖子编号")?;
        ensure!(
            id > 0 && post.bytes().all(|b| b.is_ascii_digit()),
            "无效的帖子编号"
        );
        url.push_str(&format!("/{id}"));
    }
    Ok(url)
}

impl Resource {
    pub fn parse(args: &str) -> Self {
        let mut words = args.split_whitespace();
        let kind = words.next().unwrap_or_default().into();
        let url = words.next().unwrap_or_default().into();
        let rest = words.collect::<Vec<_>>().join(" ");
        let (title, description) = rest.split_once('|').unwrap_or((&rest, ""));
        Self {
            kind,
            url,
            title: title.trim().into(),
            description: description.trim().into(),
        }
    }
}

impl Hit {
    pub fn valid(&self) -> bool {
        self.id > 0 && Catalog::checked_url(&self.resource).is_ok_and(|u| u == self.resource.url)
    }
}
#[derive(Clone)]
pub struct Catalog {
    pub pool: PgPool,
    pub engine: Option<Meili>,
    pub cache: Arc<Cache>,
    circuit: Arc<AtomicU64>,
    settings: Arc<tokio::sync::RwLock<Value>>,
}
impl Catalog {
    pub async fn open(url: &str) -> Result<Self> {
        Self::connect(url.parse()?).await
    }
    pub async fn connect(config: PgConnectOptions) -> Result<Self> {
        let max = env::var("DB_POOL_SIZE")
            .unwrap_or_else(|_| "12".into())
            .parse::<u32>()?;
        ensure!((3..=100).contains(&max), "DB_POOL_SIZE 需为 3–100");
        let pool = PgPoolOptions::new()
            .max_connections(max)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(config)
            .await?;
        if env::var("AUTO_MIGRATE").as_deref() != Ok("false") {
            sqlx::migrate!().run(&pool).await?;
        }
        let settings = Self::read_settings()?;
        Ok(Self {
            pool,
            cache: Arc::default(),
            engine: None,
            circuit: Arc::default(),
            settings: Arc::new(tokio::sync::RwLock::new(settings)),
        })
    }
    fn read_settings() -> Result<Value> {
        let raw = match env::var("SEARCH_SETTINGS") {
            Ok(path) => std::fs::read_to_string(path)?,
            Err(_) => include_str!("../search-settings.json").into(),
        };
        let v: Value = serde_json::from_str(&raw)?;
        ensure!(v["synonyms"].is_object(), "缺少 synonyms");
        Ok(v)
    }
    pub async fn reload(&self) -> Result<()> {
        let v = Self::read_settings()?;
        if let Some(engine) = &self.engine {
            engine.configure(!engine.exists().await?, &v).await?;
        }
        *self.settings.write().await = v;
        Ok(())
    }
    pub async fn settings(&self) -> Value {
        self.settings.read().await.clone()
    }
    pub fn checked_url(r: &Resource) -> Result<String> {
        ensure!(!r.gambling(), "已过滤赌博相关内容");
        Self::validate(r)
    }

    fn validate(r: &Resource) -> Result<String> {
        ensure!(KINDS[1..].contains(&r.kind.as_str()), "未知分类");
        ensure!(
            (1..=100).contains(&r.title.trim().chars().count())
                && r.description.chars().count() <= 1000,
            "标题需 1–100 字，简介最多 1000 字"
        );
        normalize_url(&r.url)
    }

    const UPSERT: &str = "INSERT INTO resources(kind,url,title,description)
        SELECT k, u, t, d FROM unnest($1::text[], $2::text[], $3::text[], $4::text[])
            AS batch(k, u, t, d)
        ON CONFLICT(url) DO UPDATE SET
        kind=excluded.kind,title=excluded.title,description=excluded.description,
        updated=clock_timestamp()
        WHERE (resources.kind,resources.title,resources.description)
          IS DISTINCT FROM (excluded.kind,excluded.title,excluded.description)";

    pub async fn save(conn: &mut sqlx::PgConnection, r: &Resource) -> Result<()> {
        let url = Self::checked_url(r)?;
        sqlx::query(Self::UPSERT)
            .bind(vec![r.kind.as_str()])
            .bind(vec![url])
            .bind(vec![r.title.trim()])
            .bind(vec![r.description.as_str()])
            .execute(conn)
            .await?;
        Ok(())
    }
    #[cfg(test)]
    pub async fn put(&self, r: &Resource) -> Result<()> {
        Self::save(&mut *self.pool.acquire().await?, r).await
    }
    pub async fn import(&self, json: &str) -> Result<usize> {
        let mut items: Vec<Resource> = serde_json::from_str(json)?;
        for (i, item) in items.iter_mut().enumerate() {
            item.url = Self::validate(item).with_context(|| format!("第 {} 条", i + 1))?;
        }
        let filtered_channels: HashSet<String> = items
            .iter()
            .filter(|r| r.kind == "频道" && r.gambling())
            .map(|r| r.url.clone())
            .collect();
        items.retain(|r| {
            !r.gambling()
                && !r
                    .url
                    .rsplit_once('/')
                    .is_some_and(|(base, _)| filtered_channels.contains(base))
        });
        let mut tx = self.pool.begin().await?;
        let mut start = 0;
        while start < items.len() {
            let mut seen = HashSet::new();
            let rows = &items[start..];
            let len = rows
                .iter()
                .take(512)
                .take_while(|r| seen.insert(&r.url))
                .count();
            let batch = &rows[..len];
            sqlx::query(Self::UPSERT)
                .bind(batch.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>())
                .bind(batch.iter().map(|r| r.url.as_str()).collect::<Vec<_>>())
                .bind(batch.iter().map(|r| r.title.trim()).collect::<Vec<_>>())
                .bind(
                    batch
                        .iter()
                        .map(|r| r.description.as_str())
                        .collect::<Vec<_>>(),
                )
                .execute(&mut *tx)
                .await
                .with_context(|| format!("第 {}–{} 条", start + 1, start + len))?;
            start += len;
        }
        sqlx::query("INSERT INTO audit(action,target) VALUES('import',$1)")
            .bind(items.len().to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(items.len())
    }
    #[cfg(test)]
    pub async fn remove(&self, url: &str) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM resources WHERE url=$1")
            .bind(normalize_url(url)?)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }
    pub async fn count(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM resources WHERE active")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub async fn search(&self, q: &str, kind: usize, page: usize) -> Result<Vec<Hit>> {
        self.window(q, kind, page * PAGE, PAGE + 1).await
    }
    pub async fn window(
        &self,
        q: &str,
        kind: usize,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        let start = Instant::now();
        let result = self.lookup(q, kind, offset, limit).await;
        self.cache.metrics.observe(start.elapsed(), result.is_err());
        result
    }

    async fn lookup(&self, q: &str, kind: usize, offset: usize, limit: usize) -> Result<Vec<Hit>> {
        ensure!(
            kind < KINDS.len() && offset <= 50000 && limit <= 512,
            "无效分类或页码"
        );
        let config = self.settings().await;
        let query = simplify(q).to_lowercase();
        let engine = self.engine.as_ref().filter(|_| {
            query.chars().any(char::is_alphanumeric) && self.circuit.load(Relaxed) <= now()
        });
        let (version, pending, stale): (String, bool, bool) = if engine.is_none()
            && !self.cache.enabled()
        {
            (String::new(), false, false)
        } else {
            sqlx::query_as("SELECT coalesce((SELECT version::text FROM category_epoch WHERE kind=$1), version::text),
            $2 AND EXISTS(SELECT FROM search_outbox),
            $2 AND EXISTS(SELECT FROM search_outbox WHERE queued<now()-interval '2 minutes' AND available IS NOT NULL)
            FROM search_epoch").bind(KINDS[kind]).bind(engine.is_some()).fetch_one(&self.pool).await?
        };
        let use_index = engine.is_some() && !stale;
        let cacheable = self.cache.enabled() && !pending;
        let mut key = String::new();
        if cacheable {
            key = format!(
                "tg:v2:{version}:{kind}:{offset}:{limit}:{use_index}:{}",
                digest(&format!("{config}:{query}"))
            );
            if let Some(hits) = self.cache.get(&key).await {
                self.cache.metrics.cache_hits.fetch_add(1, Relaxed);
                return Ok(hits);
            }
            self.cache.metrics.cache_misses.fetch_add(1, Relaxed);
        }
        let mut indexed = None;
        let count = (offset + limit + 20).min(50005);
        if let Some(m) = engine.filter(|_| use_index) {
            match m.candidates(&query, kind, 0, count).await {
                Ok(ids) => indexed = Some(ids),
                Err(e) => {
                    self.cache.metrics.meili_errors.fetch_add(1, Relaxed);
                    self.circuit.store(now() + 10, Relaxed);
                    eprintln!("搜索引擎暂不可用，10 秒后再试：{e}");
                }
            }
        }
        let mut rows = Vec::new();
        if indexed.is_none() || pending {
            rows = self
                .pg_rows(&query, kind, indexed.is_some(), count, &config)
                .await?;
        }
        if let Some(extra) = &indexed {
            rows.extend(self.load_rows(extra, kind, true).await?);
        }
        let hits: Vec<_> = Self::rank(rows, &query)
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();
        if cacheable && (!use_index || indexed.is_some()) {
            self.cache.set(&key, &hits).await
        }
        Ok(hits)
    }

    const PROJECTION:&str="SELECT r.id,r.kind,r.url,r.title,r.description,r.fingerprint,r.quality,
            (SELECT count(*) FROM opens WHERE resource_id=r.id AND opened>now()-interval '7 days') AS popularity,
            extract(epoch FROM now()-r.updated)::float8 AS age,
            coalesce((SELECT members FROM sources s WHERE s.chat_id=r.chat_id),0) AS members,
            r.chat_id IS NOT NULL AS trusted FROM resources r ";
    async fn pg_rows(
        &self,
        q: &str,
        kind: usize,
        pending: bool,
        limit: usize,
        settings: &Value,
    ) -> Result<Vec<PgRow>> {
        let mut sql = QueryBuilder::<Postgres>::new(Self::PROJECTION);
        sql.push(" WHERE active");
        if pending {
            sql.push(" AND id IN (SELECT resource_id FROM search_outbox)");
        }
        if kind != 0 {
            sql.push(" AND kind=").push_bind(KINDS[kind]);
        }
        for word in q.split_whitespace() {
            let mut forms = vec![word.to_owned()];
            if let Some(terms) = settings["synonyms"][word].as_array() {
                forms.extend(
                    terms
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_lowercase),
                );
            }
            let mut seen = HashSet::new();
            sql.push(" AND (");
            for val in forms.into_iter().flat_map(|x| [CC.s2t(&x, false), x]) {
                if !seen.insert(val.clone()) {
                    continue;
                }
                if seen.len() > 1 {
                    sql.push(" OR ");
                }
                if val.chars().count() == 2 && val.chars().all(|c| ('一'..='鿿').contains(&c)) {
                    sql.push("tg_han_pairs(body) @> ARRAY[")
                        .push_bind(val)
                        .push("]");
                } else {
                    let literal = val.replace('!', "!!").replace('%', "!%").replace('_', "!_");
                    sql.push("body LIKE ")
                        .push_bind(format!("%{literal}%"))
                        .push(" ESCAPE '!'");
                }
            }
            sql.push(")");
        }
        sql.push(" ORDER BY ");
        if !q.is_empty() {
            sql.push("(lower(title)=")
                .push_bind(q)
                .push(") DESC, starts_with(lower(title),")
                .push_bind(q)
                .push(") DESC,");
        }
        sql.push("updated DESC,id DESC LIMIT ")
            .push_bind(limit as i64);
        Ok(sql.build().fetch_all(&self.pool).await?)
    }
    pub async fn by_ids(&self, ids: &[i64], kind: usize) -> Result<Vec<Hit>> {
        Ok(self
            .load_rows(ids, kind, false)
            .await?
            .iter()
            .map(hit)
            .filter(|h| !h.resource.gambling())
            .collect())
    }
    async fn load_rows(&self, ids: &[i64], kind: usize, indexed: bool) -> Result<Vec<PgRow>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let query=format!("{} JOIN unnest($1::bigint[]) WITH ORDINALITY AS wanted(wid,ord) ON r.id=wid
            WHERE active AND ($2='' OR kind=$2)
              AND (NOT $3 OR NOT EXISTS(SELECT FROM search_outbox WHERE resource_id=r.id)) ORDER BY ord",Self::PROJECTION);
        Ok(sqlx::query(&query)
            .bind(ids)
            .bind(if kind == 0 { "" } else { KINDS[kind] })
            .bind(indexed)
            .fetch_all(&self.pool)
            .await?)
    }
    fn rank(rows: Vec<PgRow>, q: &str) -> Vec<Hit> {
        let mut ids = HashSet::new();
        let mut seen = HashSet::new();
        let mut scored = Vec::new();
        for (i, row) in rows.into_iter().enumerate() {
            let h = hit(&row);
            if !ids.insert(h.id) || h.resource.gambling() {
                continue;
            }
            if q.is_empty() {
                scored.push((0., h));
                continue;
            }
            let title = simplify(&h.resource.title).to_lowercase();
            let relevance = if title == q {
                1.0
            } else if title.contains(q) {
                0.9
            } else {
                0.75 / (1. + i as f64 / 20.)
            };
            let quality = f64::from(row.get::<i32, _>("quality")) / 100.;
            let pop = (row.get::<i64, _>("popularity") as f64).ln_1p().min(5.) / 5.;
            let freshness = 1. / (1. + row.get::<f64, _>("age").max(0.) / 2592000.);
            let reach = (row.get::<i64, _>("members") as f64).ln_1p().min(14.) / 14.;
            let trust = if row.get::<bool, _>("trusted") {
                1.
            } else {
                0.
            };
            let score = 40. * relevance
                + 20. * quality
                + 15. * pop
                + 10. * freshness
                + 10. * reach
                + 5. * trust;
            if h.resource.description.chars().count() >= 20
                && !seen.insert(row.get::<String, _>("fingerprint"))
            {
                continue;
            }
            scored.push((score, h));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().map(|(_, h)| h).collect()
    }
}
fn hit(r: &PgRow) -> Hit {
    Hit {
        id: r.get("id"),
        resource: Resource {
            kind: r.get("kind"),
            url: r.get("url"),
            title: r.get("title"),
            description: r.get("description"),
        },
    }
}
#[test]
fn public_links_only() {
    assert_eq!(normalize_url("@TeleGram").unwrap(), "https://t.me/telegram");
    assert_eq!(
        normalize_url("t.me/Telegram/42/").unwrap(),
        "https://t.me/telegram/42"
    );
    for url in [
        "https://evil.example/telegram",
        "t.me/+abcxyz",
        "t.me/c/123/4",
        "@bad link",
        "t.me/telegram/1?x=2",
        "@abcd\"",
    ] {
        assert!(normalize_url(url).is_err());
    }
}

#[test]
fn add_preserves_spaces() {
    let item = Resource::parse("视频 @Example Rust 教程 | 中文 介绍");
    assert_eq!(item.title, "Rust 教程");
    assert_eq!(item.description, "中文 介绍");
}
#[cfg(test)]
mod perf;
