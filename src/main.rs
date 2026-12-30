mod bot;
mod cache;
mod catalog;
mod meili;
mod metrics;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use bot::{Api, Bot};
use catalog::{Catalog, PAGE};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{env, fs, thread::sleep, time::Duration};

struct Telegram {
    client: Client,
    token: String,
}

impl Api for Telegram {
    fn call(&self, method: &str, data: Value) -> Result<Value> {
        let response = self
            .client
            .post(format!(
                "https://api.telegram.org/bot{}/{method}",
                self.token
            ))
            .json(&data)
            .send()
            .map_err(reqwest::Error::without_url)?;
        let body: Value = response.json().map_err(reqwest::Error::without_url)?;
        if body["ok"] != true {
            let reason = body["description"].as_str().unwrap_or("接口请求失败");
            if method == "editMessageText" && reason.contains("message is not modified") {
                return Ok(Value::Null);
            }
            if let Some(seconds) = body["parameters"]["retry_after"].as_u64() {
                sleep(Duration::from_secs(seconds));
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

fn run(db: Catalog) -> Result<()> {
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
    let name = api.call("getMe", json!({}))?["username"]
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
    eprintln!("@{name} 已启动，已收录 {} 条资源", bot.db.count()?);
    let mut last_cleanup = None;
    let mut offset = 0i64;
    let mut delay = 1;
    loop {
        let now = std::time::Instant::now();
        if last_cleanup.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(3600)) {
            if let Err(e) = bot.db.cleanup_votes() {
                eprintln!("清理旧热搜失败：{e}")
            }
            last_cleanup = Some(now);
        }
        let params = json!({
            "offset": offset, "timeout": 30, "limit": 30,
            "allowed_updates":["message","callback_query","inline_query","channel_post","edited_channel_post"]
        });
        let updates = match bot.api.call("getUpdates", params) {
            Ok(data) => {
                delay = 1;
                data
            }
            Err(e) => {
                eprintln!("轮询失败，{delay} 秒后重试：{e}");
                sleep(Duration::from_secs(delay));
                delay = (delay * 2).min(30);
                continue;
            }
        };
        for update in updates.as_array().context("无效的 getUpdates 响应")? {
            let id = update["update_id"].as_i64().context("缺少 update_id")?;
            if let Err(e) = bot.handle(update) {
                eprintln!("更新 {id} 处理失败：{e}")
            }
            offset = id + 1;
        }
    }
}

fn main() -> Result<()> {
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        bail!(".env 读取失败，请检查格式和权限")
    }
    let args: Vec<_> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        println!(
            "tg-search [run | import <file.json> | search [关键词 ...] | stats | sync | reindex]"
        );
        return Ok(());
    }
    let mut db = Catalog::open(&env::var("DATABASE_URL").context("请在 .env 设置 DATABASE_URL")?)?;
    db.engine = meili::Meili::from_env()?;
    db.cache = std::sync::Arc::new(cache::Cache::from_env()?);
    match args.first().map(String::as_str) {
        Some(action @ ("sync" | "reindex")) => {
            println!("已同步 {} 条变更", db.sync(action == "reindex")?);
        }
        None | Some("run") => run(db)?,
        Some("import") => {
            let path = args.get(1).context("用法 tg-search import <file.json>")?;
            let n = db.import(&fs::read_to_string(path)?)?;
            println!("已处理 {n} 条，共 {} 条资源", db.count()?);
        }
        Some("search") => {
            let q = args[1..].join(" ");
            let hits = db.search(&q, 0, 0)?;
            if hits.is_empty() {
                println!("没有匹配的资源")
            }
            for hit in hits.iter().take(PAGE) {
                let r = &hit.resource;
                println!("【{}】{}\n{}\n{}", r.kind, r.title, r.url, r.description);
            }
        }
        Some("stats") => println!("共 {} 条资源", db.count()?),
        _ => bail!("未知命令，使用 tg-search --help 查看帮助"),
    }
    Ok(())
}
