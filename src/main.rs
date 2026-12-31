mod bot;
mod cache;
mod catalog;
mod community;
mod gambling;
mod history;
mod inbox;
mod indexer;
mod meili;
mod metrics;
mod session;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use bot::{Api, Bot};
use catalog::{Catalog, PAGE};
use reqwest::Client;
use serde_json::{Value, json};
use std::{env, fs, sync::Arc, time::Duration};

struct Telegram {
    client: Client,
    token: String,
}

#[async_trait::async_trait]
impl Api for Telegram {
    async fn call(&self, method: &str, data: Value) -> Result<Value> {
        let response = self
            .client
            .post(format!(
                "https://api.telegram.org/bot{}/{method}",
                self.token
            ))
            .json(&data)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let body: Value = response.json().await.map_err(reqwest::Error::without_url)?;
        if body["ok"] != true {
            let reason = body["description"].as_str().unwrap_or("接口请求失败");
            if method == "editMessageText" && reason.contains("message is not modified") {
                return Ok(Value::Null);
            }
            if let Some(seconds) = body["parameters"]["retry_after"].as_u64() {
                return Err(inbox::Retry(seconds).into());
            }
            bail!("{method}: {}", reason.replace(&self.token, "[redacted]"))
        }
        Ok(body["result"].clone())
    }
}

fn ids(key: &str) -> Result<Vec<i64>> {
    env::var(key)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse()
                .with_context(|| format!("{key} 必须是逗号分隔的数字 ID"))
        })
        .collect()
}

async fn run(db: Catalog) -> Result<()> {
    let token = env::var("BOT_TOKEN").context("请在 .env 设置 BOT_TOKEN")?;
    ensure!(
        !token.is_empty()
            && token.contains(':')
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b)),
        "BOT_TOKEN 格式有误"
    );
    let api = Telegram {
        token,
        client: Client::builder()
            .timeout(Duration::from_secs(45))
            .connect_timeout(Duration::from_secs(10))
            .build()?,
    };
    let name = api.call("getMe", json!({})).await?["username"]
        .as_str()
        .context("缺少机器人用户名")?
        .to_owned();
    if let Ok(addr) = env::var("METRICS_ADDR") {
        let local = db.cache.metrics.listen(addr.parse()?)?;
        eprintln!("指标地址 http://{local}/metrics");
    }
    db.start_worker();
    let mut bot = Bot::new(
        api,
        db,
        name.clone(),
        ids("ADMIN_IDS")?,
        ids("CHANNEL_IDS")?,
    );
    bot.reviewers = ids("REVIEWER_IDS")?;
    let workers = env::var("BOT_WORKERS")
        .unwrap_or_else(|_| "6".into())
        .parse::<usize>()?;
    ensure!((1..=64).contains(&workers), "BOT_WORKERS 必须为 1–64");
    eprintln!("@{name} 已启动，已收录 {} 条资源", bot.db.count().await?);
    Arc::new(bot).launch(workers);
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        bail!(".env 读取失败，请检查格式和权限")
    }
    let args: Vec<_> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        println!(
            "tg-search [run | import <file.json> | import-history <result.json> | search [关键词 ...] | stats | sync | reindex | replay <id|index> | dead | migrate]"
        );
        return Ok(());
    }
    let url = env::var("DATABASE_URL").context("请在 .env 设置 DATABASE_URL")?;
    if args.first().is_some_and(|v| v == "migrate") {
        let pool = sqlx::PgPool::connect(&url).await?;
        sqlx::migrate!().run(&pool).await?;
        return Ok(());
    }
    let mut db = Catalog::open(&url).await?;
    db.engine = meili::Meili::from_env()?;
    db.cache = std::sync::Arc::new(cache::Cache::from_env()?);
    match args.first().map(String::as_str) {
        Some("dead") => {
            let rows:Vec<(i64,String)>=sqlx::query_as("SELECT id,last_error FROM inbox WHERE payload IS NOT NULL AND available IS NULL ORDER BY id LIMIT 100").fetch_all(&db.pool).await?;
            for (id, reason) in rows {
                println!("{id} {reason}");
            }
            let n: i64 =
                sqlx::query_scalar("SELECT count(*) FROM search_outbox WHERE available IS NULL")
                    .fetch_one(&db.pool)
                    .await?;
            println!("索引死信 {n}");
        }
        Some("replay") => {
            let arg = args.get(1).context("replay <id|index>")?;
            let id = if arg == "index" {
                None
            } else {
                Some(arg.parse()?)
            };
            println!("已重新入队 {} 条", db.replay(id).await?);
        }
        Some(action @ ("sync" | "reindex")) => {
            println!("已同步 {} 条变更", db.sync(action == "reindex").await?);
        }
        None | Some("run") => run(db).await?,
        Some("import-history") => {
            let path = args
                .get(1)
                .context("用法 tg-search import-history <result.json>")?;
            let count = db
                .import_history(&fs::read_to_string(path)?, &ids("CHANNEL_IDS")?)
                .await?;
            println!("新增 {count} 条历史帖子");
        }
        Some("import") => {
            let path = args.get(1).context("用法 tg-search import <file.json>")?;
            let n = db.import(&fs::read_to_string(path)?).await?;
            println!("已处理 {n} 条，共 {} 条资源", db.count().await?);
        }
        Some("search") => {
            let q = args[1..].join(" ");
            let hits = db.search(&q, 0, 0).await?;
            if hits.is_empty() {
                println!("没有匹配的资源")
            }
            for hit in hits.iter().take(PAGE) {
                let r = &hit.resource;
                println!("【{}】{}\n{}\n{}", r.kind, r.title, r.url, r.description);
            }
        }
        Some("stats") => println!("共 {} 条资源", db.count().await?),
        _ => bail!("未知命令，使用 tg-search --help 查看帮助"),
    }
    Ok(())
}
