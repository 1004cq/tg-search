use crate::{
    cache::{Cache, digest},
    meili::Meili,
};
use anyhow::{Context, Result, bail, ensure};
use postgres::{
    NoTls,
    types::{ToSql, Type},
};
use r2d2_postgres::PostgresConnectionManager;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

pub const KINDS: [&str; 8] = [
    "全部", "群组", "频道", "视频", "音乐", "电影", "新闻", "其他",
];
pub const PAGE: usize = 5;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub kind: String,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
}
pub struct Hit {
    pub id: i64,
    pub resource: Resource,
}

fn normalize_url(raw: &str) -> Result<String> {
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

#[derive(Clone)]
pub struct Catalog {
    pool: r2d2::Pool<PostgresConnectionManager<NoTls>>,
    pub engine: Option<Meili>,
    pub cache: Arc<Cache>,
}

impl Catalog {
    pub fn open(url: &str) -> Result<Self> {
        let config = url
            .parse::<postgres::Config>()
            .context("DATABASE_URL 无效")?;
        Self::connect(config)
    }

    pub fn connect(config: postgres::Config) -> Result<Self> {
        let manager = PostgresConnectionManager::new(config, NoTls);
        let pool = r2d2::Pool::builder()
            .max_size(2)
            .min_idle(Some(1))
            .connection_timeout(std::time::Duration::from_secs(8))
            .build(manager)?;
        pool.get()?.batch_execute(include_str!("../schema.sql"))?;
        Ok(Self {
            pool,
            engine: None,
            cache: Arc::default(),
        })
    }

    fn checked_url(r: &Resource) -> Result<String> {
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

    pub fn put(&self, r: &Resource) -> Result<()> {
        let url = Self::checked_url(r)?;
        self.pool.get()?.execute(
            Self::UPSERT,
            &[
                &std::slice::from_ref(&r.kind),
                &std::slice::from_ref(&url),
                &std::slice::from_ref(&r.title.trim()),
                &std::slice::from_ref(&r.description),
            ],
        )?;
        Ok(())
    }

    pub fn import(&self, json: &str) -> Result<usize> {
        let mut items: Vec<Resource> = serde_json::from_str(json)?;
        for (i, item) in items.iter_mut().enumerate() {
            item.url = Self::checked_url(item).with_context(|| format!("第 {} 条", i + 1))?;
        }
        let mut db = self.pool.get()?;
        let mut tx = db.transaction()?;
        let stmt = tx.prepare(Self::UPSERT)?;
        // A single INSERT cannot update the same target twice. Split on
        // repeated normalized URLs so edits keep their original order.
        let mut start = 0;
        while start < items.len() {
            let mut seen = HashSet::new();
            let mut kinds = vec![];
            let mut urls = vec![];
            let mut titles = vec![];
            let mut descriptions = vec![];
            for r in items[start..].iter().take(512) {
                if !seen.insert(&r.url) {
                    break;
                }
                kinds.push(&r.kind);
                urls.push(&r.url);
                titles.push(r.title.trim());
                descriptions.push(&r.description);
            }
            let end = start + urls.len();
            tx.execute(&stmt, &[&kinds, &urls, &titles, &descriptions])
                .with_context(|| format!("第 {}–{} 条", start + 1, end))?;
            start = end;
        }
        tx.commit()?;
        Ok(items.len())
    }

    pub fn remove(&self, url: &str) -> Result<bool> {
        Ok(self.pool.get()?.execute(
            "DELETE FROM resources WHERE url=$1",
            &[&normalize_url(url)?],
        )? > 0)
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self
            .pool
            .get()?
            .query_one("SELECT count(*) FROM resources", &[])?
            .get(0))
    }

    pub fn search(&self, query: &str, kind: usize, page: usize) -> Result<Vec<Hit>> {
        let start = Instant::now();
        let result = self.lookup(query, kind, page);
        self.cache.metrics.observe(start.elapsed(), result.is_err());
        result
    }

    fn by_ids(conn: &mut postgres::Client, ids: &[i64]) -> Result<Vec<Hit>> {
        let rows = conn.query_typed(
            "SELECT id,kind,url,title,description FROM resources
             WHERE id=ANY($1) ORDER BY array_position($1,id)",
            &[(&ids, Type::INT8_ARRAY)],
        )?;
        Ok(rows.into_iter().map(hit).collect())
    }

    fn lookup(&self, query: &str, kind: usize, page: usize) -> Result<Vec<Hit>> {
        ensure!(kind < KINDS.len() && page <= 10000, "无效分类或页码");
        let mut conn = self.pool.get()?;
        let engine = self
            .engine
            .as_ref()
            .filter(|_| query.chars().any(char::is_alphanumeric));
        let mut key = None;
        let mut use_engine = false;
        if self.cache.enabled() || engine.is_some() {
            let state = conn.query_typed_one(
                "SELECT version::text, EXISTS(SELECT FROM search_outbox) FROM search_epoch",
                &[],
            )?;
            let version: String = state.get(0);
            use_engine = engine.is_some() && !state.get::<_, bool>(1);
            if self.cache.enabled() {
                let name = format!(
                    "tg:results:{version}:{use_engine}:{kind}:{page}:{}",
                    digest(query)
                );
                if let Some(ids) = self.cache.get(&name) {
                    let hits = Self::by_ids(&mut conn, &ids)?;
                    if hits.len() == ids.len() {
                        self.cache.metrics.cache_hits.fetch_add(1, Relaxed);
                        return Ok(hits);
                    }
                }
                self.cache.metrics.cache_misses.fetch_add(1, Relaxed);
                key = Some(name);
            }
        }
        let hits = if let Some(engine) = engine.filter(|_| use_engine) {
            match engine.search(query, kind, page) {
                Ok(ids) => {
                    let hits = Self::by_ids(&mut conn, &ids)?;
                    if hits.len() != ids.len()
                        || conn
                            .query_typed_one("SELECT EXISTS(SELECT FROM search_outbox)", &[])?
                            .get::<_, bool>(0)
                    {
                        return Self::postgres_search(&mut conn, query, kind, page);
                    }
                    hits
                }
                Err(e) => {
                    self.cache.metrics.meili_errors.fetch_add(1, Relaxed);
                    eprintln!("Meilisearch 查询失败，回退 PostgreSQL：{e}");
                    return Self::postgres_search(&mut conn, query, kind, page);
                }
            }
        } else {
            Self::postgres_search(&mut conn, query, kind, page)?
        };
        if let Some(key) = key {
            let ids: Vec<_> = hits.iter().map(|h| h.id).collect();
            self.cache.set(&key, &ids);
        }
        Ok(hits)
    }

    fn postgres_search(
        conn: &mut postgres::Client,
        query: &str,
        kind: usize,
        page: usize,
    ) -> Result<Vec<Hit>> {
        let limit = (PAGE + 1) as i64;
        let offset = (page * PAGE) as i64;
        let mut args: Vec<(&(dyn ToSql + Sync), Type)> =
            vec![(&limit, Type::INT8), (&offset, Type::INT8)];
        let mut sql =
            String::from("SELECT id,kind,url,title,description FROM resources WHERE true");
        if kind != 0 {
            args.push((&KINDS[kind], Type::TEXT));
            sql.push_str(" AND kind=$3");
        }
        // Match literal substrings, including %, _ and the escape character itself.
        let patterns: Vec<_> = query
            .split_whitespace()
            .map(|w| {
                let is_pair =
                    w.chars().count() == 2 && w.chars().all(|c| ('一'..='鿿').contains(&c));
                if is_pair {
                    (w.to_owned(), true)
                } else {
                    (
                        format!(
                            "%{}%",
                            w.replace('!', "!!").replace('%', "!%").replace('_', "!_")
                        ),
                        false,
                    )
                }
            })
            .collect();
        for (pattern, is_pair) in &patterns {
            args.push((pattern, Type::TEXT));
            let n = args.len();
            if *is_pair {
                sql.push_str(&format!(" AND tg_han_pairs(body) @> ARRAY[${n}]"));
            } else {
                sql.push_str(&format!(" AND body LIKE lower(${n}) ESCAPE '!'"));
            }
        }
        if !patterns.is_empty() {
            args.push((&query, Type::TEXT));
            let n = args.len();
            sql.push_str(&format!(
                " ORDER BY (lower(title)=lower(${n})) DESC, starts_with(lower(title),lower(${n})) DESC,"
            ));
        } else {
            sql.push_str(" ORDER BY");
        }
        sql.push_str(" updated DESC,id DESC LIMIT $1 OFFSET $2");
        let rows = conn.query_typed(&sql, &args)?;
        Ok(rows.into_iter().map(hit).collect())
    }
}

fn hit(row: postgres::Row) -> Hit {
    Hit {
        id: row.get(0),
        resource: Resource {
            kind: row.get(1),
            url: row.get(2),
            title: row.get(3),
            description: row.get(4),
        },
    }
}

impl Catalog {
    fn pending(&self) -> Result<bool> {
        Ok(self
            .pool
            .get()?
            .query_one("SELECT EXISTS(SELECT FROM search_outbox)", &[])?
            .get(0))
    }

    fn prepare(&self, reindex: bool) -> Result<()> {
        let engine = self.engine.as_ref().context("请先配置 MEILI_URL")?;
        let missing = !engine.exists()?;
        if missing || reindex {
            self.pool.get()?.execute(
                "INSERT INTO search_outbox(resource_id) SELECT id FROM resources
                ON CONFLICT(resource_id) DO NOTHING",
                &[],
            )?;
        }
        engine.configure(missing)
    }

    fn batch(&self) -> Result<usize> {
        let engine = self.engine.as_ref().context("请先配置 MEILI_URL")?;
        let mut conn = self.pool.get()?;
        let mut tx = conn.transaction()?;
        // Serialize publishers, but never lock a resource or queue row during HTTP.
        let locked: bool = tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock('search_outbox'::regclass::oid::bigint)",
                &[],
            )?
            .get(0);
        if !locked {
            bail!("另一同步任务正在运行")
        }
        let rows = tx.query(
            "SELECT q.revision,q.resource_id,r.kind,r.url,r.title,r.description,
                (extract(epoch FROM r.updated)*1000000)::bigint
            FROM search_outbox q LEFT JOIN resources r ON q.resource_id=r.id
            ORDER BY q.revision LIMIT 256",
            &[],
        )?;
        let mut docs = vec![];
        let mut deletes = vec![];
        let mut revisions = vec![];
        for row in rows {
            revisions.push(row.get::<_, i64>(0));
            let id = row.get::<_, i64>(1);
            if let Some(kind) = row.get::<_, Option<String>>(2) {
                let url = row.get::<_, String>(3);
                docs.push(json!({"id":id,"kind":kind,
                    "username":url.trim_start_matches("https://t.me/"),
                    "title":row.get::<_,String>(4),"description":row.get::<_,String>(5),
                    "updated":row.get::<_,i64>(6)}));
            } else {
                deletes.push(id);
            }
        }
        // A POST to a removed index can silently create a partial replacement.
        ensure!(engine.exists()?, "搜索索引已丢失，需要重新初始化");
        engine.apply(&docs, &deletes)?;
        if !revisions.is_empty() {
            // Concurrent updates have different revisions and must be replayed.
            tx.execute(
                "DELETE FROM search_outbox WHERE revision=ANY($1)",
                &[&revisions],
            )?;
        }
        tx.commit()?;
        Ok(revisions.len())
    }

    pub fn sync(&self, reindex: bool) -> Result<usize> {
        self.prepare(reindex)?;
        self.drain_queue()
    }

    fn drain_queue(&self) -> Result<usize> {
        let mut total = 0;
        while self.pending()? {
            total += self.batch()?;
        }
        Ok(total)
    }

    pub fn start_worker(&self) {
        if self.engine.is_none() {
            return;
        }
        let db = self.clone();
        thread::spawn(move || {
            let mut prepared = false;
            let mut checked = std::time::Instant::now();
            let mut delay = 1;
            loop {
                if checked.elapsed() >= Duration::from_secs(60) {
                    prepared = prepared
                        && db
                            .engine
                            .as_ref()
                            .is_some_and(|m| m.exists().unwrap_or(false));
                    checked = std::time::Instant::now();
                }
                let result = if prepared {
                    db.drain_queue()
                } else {
                    db.sync(false)
                };
                match result {
                    Ok(_) => {
                        prepared = true;
                        delay = 1;
                        thread::sleep(Duration::from_millis(750));
                    }
                    Err(e) => {
                        db.cache.metrics.sync_errors.fetch_add(1, Relaxed);
                        prepared = false;
                        eprintln!("索引同步失败，{delay} 秒后重试：{e}");
                        thread::sleep(Duration::from_secs(delay));
                        delay = (delay * 2).min(60);
                    }
                }
            }
        });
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

impl Catalog {
    pub fn record_vote(&self, query: &str, user: i64, hits: &[Hit]) -> Result<()> {
        let term = query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if term.len() > 60
            || !(2..=24).contains(&term.chars().count())
            || !term.chars().all(|c| c.is_alphabetic() || c == ' ')
            || !hits
                .iter()
                .take(PAGE)
                .any(|h| h.resource.title.to_lowercase().contains(&term))
        {
            return Ok(());
        }
        // A separate pseudonym for each term and UTC date. Never store the user ID.
        let vote = "INSERT INTO search_votes(term,voter)
            SELECT $1,encode(sha256(convert_to($1 || ':' || (now() AT TIME ZONE 'UTC')::date::text || ':' || $2,'UTF8')),'hex')
            ON CONFLICT DO NOTHING";
        self.pool
            .get()?
            .execute(vote, &[&term, &user.to_string()])?;
        Ok(())
    }

    pub fn cleanup_votes(&self) -> Result<()> {
        self.pool.get()?.execute(
            "DELETE FROM search_votes WHERE day < (now() AT TIME ZONE 'UTC')::date",
            &[],
        )?;
        Ok(())
    }

    pub fn hot(&self) -> Result<Vec<String>> {
        let rows = self.pool.get()?.query(
            "SELECT term FROM search_votes
            WHERE day=(now() AT TIME ZONE 'UTC')::date
            GROUP BY term HAVING count(*) >= 3
            ORDER BY count(*) DESC,term LIMIT 10",
            &[],
        )?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }
}

#[cfg(test)]
mod perf;
