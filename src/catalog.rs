use anyhow::{Context, Result, bail, ensure};
use postgres::{GenericClient, NoTls, types::ToSql};
use r2d2_postgres::PostgresConnectionManager;
use serde::Deserialize;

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

pub struct Catalog(r2d2::Pool<PostgresConnectionManager<NoTls>>);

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
        Ok(Self(pool))
    }

    fn upsert(db: &mut impl GenericClient, r: &Resource) -> Result<()> {
        ensure!(KINDS[1..].contains(&r.kind.as_str()), "未知分类");
        let url = normalize_url(&r.url)?;
        let title = r.title.trim();
        ensure!(
            (1..=100).contains(&title.chars().count()) && r.description.chars().count() <= 1000,
            "标题需 1–100 字，简介最多 1000 字"
        );
        db.execute(
            "INSERT INTO resources(kind,url,title,description)
            VALUES($1,$2,$3,$4) ON CONFLICT(url) DO UPDATE SET
            kind=excluded.kind,title=excluded.title,description=excluded.description,
            updated=clock_timestamp()",
            &[&r.kind, &url, &title, &r.description],
        )?;
        Ok(())
    }

    pub fn put(&self, r: &Resource) -> Result<()> {
        Self::upsert(&mut *self.0.get()?, r)
    }

    pub fn import(&self, json: &str) -> Result<usize> {
        let items: Vec<Resource> = serde_json::from_str(json)?;
        let mut db = self.0.get()?;
        let mut tx = db.transaction()?;
        for (i, item) in items.iter().enumerate() {
            Self::upsert(&mut tx, item).with_context(|| format!("第 {} 条", i + 1))?;
        }
        tx.commit()?;
        Ok(items.len())
    }

    pub fn remove(&self, url: &str) -> Result<bool> {
        Ok(self.0.get()?.execute(
            "DELETE FROM resources WHERE url=$1",
            &[&normalize_url(url)?],
        )? > 0)
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self
            .0
            .get()?
            .query_one("SELECT count(*) FROM resources", &[])?
            .get(0))
    }

    pub fn search(&self, query: &str, kind: usize, page: usize) -> Result<Vec<Hit>> {
        if kind >= KINDS.len() || page > 10000 {
            bail!("无效分类或页码")
        }
        let limit = (PAGE + 1) as i64;
        let offset = (page * PAGE) as i64;
        let mut args: Vec<&(dyn ToSql + Sync)> = vec![&limit, &offset];
        let mut sql =
            String::from("SELECT id,kind,url,title,description FROM resources WHERE true");
        if kind != 0 {
            args.push(&KINDS[kind]);
            sql.push_str(" AND kind=$3");
        }
        // Match literal substrings, including %, _ and the escape character itself.
        let patterns: Vec<_> = query
            .split_whitespace()
            .map(|w| {
                format!(
                    "%{}%",
                    w.replace('!', "!!").replace('%', "!%").replace('_', "!_")
                )
            })
            .collect();
        for pattern in &patterns {
            args.push(pattern);
            sql.push_str(&format!(" AND body LIKE lower(${}) ESCAPE '!'", args.len()));
        }
        if !patterns.is_empty() {
            args.push(&query);
            sql.push_str(&format!(" ORDER BY (lower(title)=lower(${0})) DESC, starts_with(lower(title),lower(${0})) DESC,",args.len()));
        } else {
            sql.push_str(" ORDER BY");
        }
        sql.push_str(" updated DESC,id DESC LIMIT $1 OFFSET $2");
        let rows = self.0.get()?.query(&sql, &args)?;
        Ok(rows
            .into_iter()
            .map(|row| Hit {
                id: row.get(0),
                resource: Resource {
                    kind: row.get(1),
                    url: row.get(2),
                    title: row.get(3),
                    description: row.get(4),
                },
            })
            .collect())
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
