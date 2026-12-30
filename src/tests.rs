use super::*;
use catalog::Resource;
use std::cell::RefCell;

#[derive(Default)]
struct Mock(RefCell<Vec<(String, Value)>>);
impl Api for Mock {
    fn call(&self, method: &str, data: Value) -> Result<Value> {
        self.0.borrow_mut().push((method.into(), data));
        Ok(Value::Null)
    }
}
impl Mock {
    fn last(&self, expected: &str) -> Value {
        let calls = self.0.borrow();
        let (method, data) = calls.last().unwrap();
        assert_eq!(method, expected);
        data.clone()
    }
}

#[test]
#[ignore = "requires TEST_DATABASE_URL"]
fn postgres_and_bot() -> Result<()> {
    with_db("bot", exercise)
}

pub(crate) fn with_db(label: &str, exercise: impl FnOnce(Catalog) -> Result<()>) -> Result<()> {
    let mut config = env::var("TEST_DATABASE_URL")?.parse::<postgres::Config>()?;
    let mut conn = config.connect(postgres::NoTls)?;
    let schema = format!("tg_test_{label}_{}", std::process::id());
    conn.batch_execute(&format!(
        "CREATE EXTENSION IF NOT EXISTS pg_trgm; CREATE SCHEMA {schema}"
    ))?;
    config.options(&format!("-c search_path={schema},public"));
    let result = exercise(Catalog::connect(config)?);
    conn.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))?;
    result
}

fn exercise(db: Catalog) -> Result<()> {
    let data = include_str!("../resources.example.json");
    db.import(data)?;
    db.import(data)?;
    assert_eq!(db.count()?, 2);
    assert_eq!(db.search("机器人 API", 2, 0)?.len(), 1);
    assert!(db.search("Telegram", 1, 0)?.is_empty());
    assert!(db.import(r#"[{"kind":"新闻","title":"test","url":"@testing"},{"kind":"无效","url":"@invalid","title":"test"}]"#).is_err());
    assert_eq!(db.count()?, 2);
    db.put(&Resource::parse("群组 @BotNews 新标题 !%_ | 测试"))?;
    assert_eq!(db.search("!%_", 1, 0)?.len(), 1);
    assert_eq!(db.search("_", 0, 0)?.len(), 1);
    assert!(db.search("机器人", 0, 0)?.is_empty());
    assert!(db.remove("https://t.me/BOTNEWS")?);
    let mut bot = Bot::new(Mock::default(), db, "testbot".into(), vec![8], vec![-42]);
    let msg = |user, text: &str| json!({"update_id":9,"message":{"from":{"id":user},"chat":{"id":user,"type":"private"},"text":text}});
    let add = "/add 视频 @TestChannel Rust <&> | 中文教程";
    bot.handle(&msg(7, add))?;
    assert_eq!(bot.db.count()?, 1);
    bot.handle(&msg(8, add))?;
    bot.handle(&msg(7, "rust 教程"))?;
    assert!(
        bot.api.last("sendMessage")["text"]
            .as_str()
            .unwrap()
            .contains("&lt;&amp;&gt;")
    );
    let post = |id, n| json!({"channel_post":{"chat":{"id":id,"type":"channel","username":"TestChannel"},"message_id":n,"video":{},"caption":"Rust 教程"}});
    bot.handle(&post(-43, 6))?;
    assert_eq!(bot.db.count()?, 2);
    for n in 1..=5 {
        bot.handle(&post(-42, n))?;
    }
    let mut edit = post(-42, 1)["channel_post"].clone();
    edit["caption"] = json!("新版 Rust 教程");
    bot.handle(&json!({"edited_channel_post":edit}))?;
    assert_eq!(bot.db.search("新版", 3, 0)?.len(), 1);
    bot.handle(&msg(7, "Rust"))?;
    let keyboard = bot.api.last("sendMessage")["reply_markup"]["inline_keyboard"].clone();
    let data = &keyboard[2][0]["callback_data"];
    assert_eq!(data, "9:0:1");
    let callback = |user| json!({"callback_query":{"id":"x","from":{"id":user},"message":{"message_id":2,"chat":{"id":7}},"data":data}});
    bot.handle(&callback(8))?;
    assert!(bot.api.last("answerCallbackQuery")["text"].is_string());
    bot.handle(&callback(7))?;
    let page = bot.api.last("editMessageText");
    assert!(page["text"].as_str().unwrap().contains("第 2 页"));
    assert_eq!(
        page["reply_markup"]["inline_keyboard"][2][0]["callback_data"],
        "9:0:0"
    );
    bot.handle(&json!({"inline_query":{"id":"q","from":{"id":7},"query":"rust","offset":"0"}}))?;
    let response = bot.api.last("answerInlineQuery");
    assert_eq!(response["results"].as_array().unwrap().len(), 5);
    assert_eq!(response["next_offset"], "1");
    Ok(())
}

#[test]
#[ignore = "requires TEST_DATABASE_URL, MEILI_URL and MEILI_MASTER_KEY"]
fn meili_sync_and_fallback() -> Result<()> {
    dotenvy::dotenv().ok();
    let index = format!(
        "tg_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros()
    );
    let engine = meili::Meili::new(
        &env::var("MEILI_URL")?,
        env::var("MEILI_MASTER_KEY")?,
        index.clone(),
    )?;
    let result = with_db("meili", |mut db| {
        db.engine = Some(engine.clone());
        let item = Resource::parse("频道 @TestChannel 机器人开发教程");
        db.put(&item)?;
        db.put(&item)?;
        assert_eq!(db.sync(false)?, 1);
        db.put(&item)?;
        assert_eq!(db.sync(false)?, 0);
        assert!(db.import(r#"[{"kind":"音乐","title":"test","url":"@testing"},{"kind":"invalid","title":"bad","url":"@testing"}]"#).is_err());
        assert_eq!(db.sync(false)?, 0);
        assert_eq!(engine.search("开发", 2, 0)?.len(), 1);
        assert_eq!(db.search("教学", 0, 0)?.len(), 1);
        assert_eq!(db.search("bot", 0, 0)?.len(), 1);
        assert!(db.search("教学", 3, 0)?.is_empty());
        let bad = meili::Meili::new("http://127.0.0.1:1", "fake".into(), index)?;
        db.engine = Some(bad);
        assert_eq!(db.search("机器人", 0, 0)?.len(), 1);
        db.put(&Resource::parse("视频 @TestChannel Rust 入门"))?;
        assert!(db.sync(false).is_err());
        db.engine = Some(engine.clone());
        assert_eq!(db.search("入门", 3, 0)?.len(), 1);
        assert_eq!(db.sync(false)?, 1);
        assert!(engine.search("机器人", 0, 0)?.is_empty());
        assert_eq!(engine.search("Rust", 3, 0)?.len(), 1);
        for n in 1..=6 {
            db.put(&Resource::parse(&format!(
                "群组 @TestChannel/{n} Rust 项目"
            )))?;
        }
        assert_eq!(db.sync(false)?, 6);
        assert_eq!(engine.search("Rust", 1, 1)?.len(), 1);
        assert_eq!(db.sync(true)?, 7);
        engine.drop_test_index()?;
        assert_eq!(db.sync(false)?, 7);
        assert!(db.remove("@TestChannel")?);
        assert_eq!(db.sync(false)?, 1);
        assert!(engine.search("Rust", 3, 0)?.is_empty());
        Ok(())
    });
    if engine.exists()? {
        engine.drop_test_index()?;
    }
    result
}

#[test]
#[ignore = "requires TEST_DATABASE_URL"]
fn hot_and_limits() -> Result<()> {
    with_db("hot", |mut db| {
        db.cache = std::sync::Arc::new(cache::Cache::new("", 5, 0)?);
        db.put(&Resource::parse("频道 @RustNews Rust 教程 | 私有词"))?;
        let mut bot = Bot::new(Mock::default(), db, "testbot".into(), vec![8], vec![]);
        let msg = |user, text: &str| {
            json!({"update_id":user,"message":{
            "from":{"id":user},"chat":{"id":user,"type":"private"},"text":text}})
        };
        for user in [1, 1, 2] {
            bot.handle(&msg(user, "Rust"))?;
        }
        assert!(bot.db.hot()?.is_empty());
        bot.handle(&msg(3, "RUST"))?;
        for user in 1..=3 {
            bot.handle(&msg(user, "私有词"))?;
        }
        assert_eq!(bot.db.hot()?, vec!["rust"]);
        bot.handle(&msg(8, "/hot"))?;
        let hot =
            bot.api.last("sendMessage")["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .clone();
        assert_eq!(hot, "hot:rust");
        bot.handle(
            &json!({"update_id":123,"callback_query":{"id":"a","data":hot,
            "message":{"chat":{"id":8},"message_id":22},"from":{"id":8}}}),
        )?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("Rust 教程")
        );
        bot.handle(&msg(8, "/metrics"))?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("平均")
        );
        bot.handle(&msg(2, "/metrics"))?;
        assert!(
            !bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("平均")
        );
        bot.db.cache = std::sync::Arc::new(cache::Cache::new("", 1, 0)?);
        bot.handle(&msg(5, "Rust"))?;
        bot.handle(&json!({"callback_query":{"id":"q","from":{"id":5},"message":{"message_id":22,"chat":{"id":5}},"data":"5:2:0"}}))?;
        assert!(
            bot.api.last("answerCallbackQuery")["text"]
                .as_str()
                .unwrap()
                .contains("频繁")
        );
        bot.handle(&json!({"inline_query":{"from":{"id":5},"id":"i","query":"Rust"}}))?;
        assert_eq!(bot.api.last("answerInlineQuery")["results"], json!([]));
        bot.handle(&msg(5, "/browse"))?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("频繁")
        );
        bot.db.cleanup_votes()?;
        Ok(())
    })
}

#[test]
#[ignore = "requires TEST_DATABASE_URL and REDIS_URL"]
fn redis_cache_and_limits() -> Result<()> {
    use std::sync::{Arc, atomic::Ordering::Relaxed};
    dotenvy::dotenv().ok();
    let url = env::var("REDIS_URL")?;
    with_db("redis", |mut db| {
        db.cache = Arc::new(cache::Cache::new(&url, 2, 60)?);
        let first = db.cache.clone();
        let second = cache::Cache::new(&url, 2, 60)?;
        let user = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros() as i64;
        assert!(first.allow(user));
        assert!(second.allow(user));
        assert!(!first.allow(user));
        assert!(second.allow(user + 1));
        db.put(&Resource::parse("频道 @DevNews Rust 教程"))?;
        assert_eq!(db.search("Rust", 0, 0)?.len(), 1);
        assert_eq!(db.search("Rust", 0, 0)?.len(), 1);
        assert_eq!(first.metrics.cache_hits.load(Relaxed), 1);
        assert!(db.search("Rust", 1, 0)?.is_empty());
        assert!(db.search("Rust", 0, 1)?.is_empty());
        assert_eq!(first.metrics.cache_misses.load(Relaxed), 3);
        db.put(&Resource::parse("群组 @DevNews 其他内容"))?;
        assert!(db.search("Rust", 0, 0)?.is_empty());
        db.put(&Resource::parse("群组 @DevNews Rust 教程"))?;
        assert_eq!(db.search("Rust", 0, 0)?.len(), 1);
        db.remove("@DevNews")?;
        assert!(db.search("Rust", 0, 0)?.is_empty());
        assert_eq!(first.metrics.redis_errors.load(Relaxed), 0);
        db.cache = Arc::new(cache::Cache::new("redis://127.0.0.1:1/", 1, 60)?);
        assert!(db.cache.allow(4));
        assert!(!db.cache.allow(4));
        db.put(&Resource::parse("频道 @DevNews Rust 教程"))?;
        assert_eq!(db.search("Rust", 0, 0)?.len(), 1);
        assert_eq!(db.cache.metrics.redis_errors.load(Relaxed), 1);
        Ok(())
    })
}

#[test]
#[ignore = "requires TEST_DATABASE_URL"]
fn batched_import_and_han_pairs() -> Result<()> {
    with_db("bulk", |db| {
        let mut rows: Vec<_> = (1..=515)
            .map(|n| {
                json!({
                    "kind":"频道","title":format!("课程 {n}"),"url":format!("t.me/Archives/{n}")
                })
            })
            .collect();
        let failed = json!({"kind":"群组","title":"数据库\u{0}错误","url":"@InvalidText"});
        rows.push(failed);
        assert!(db.import(&serde_json::to_string(&rows)?).is_err());
        assert_eq!(db.count()?, 0, "the first 512 must also roll back");
        rows.pop();
        rows.push(json!({"kind":"视频","title":"机器人开发教程","url":"https://t.me/archives/515","description":"Rust 入门"}));
        rows.push(json!({"kind":"群组","title":"教程","url":"@devgroup"}));
        rows.push(json!({"kind":"群组","title":"教程","url":"@DevGroup"}));
        let data = serde_json::to_string(&rows)?;
        assert_eq!(db.import(&data)?, 518);
        assert_eq!(db.count()?, 516);
        assert_eq!(db.search("课程", 2, 102)?.len(), 4);
        assert_eq!(db.search("教程", 0, 0)?[0].resource.title, "教程");
        assert_eq!(db.search("器人 Rust", 3, 0)?.len(), 1);
        assert_eq!(db.search("开发 入门", 3, 0)?.len(), 1);
        assert!(db.search("开教", 0, 0)?.is_empty());
        assert!(db.search("教程", 2, 0)?.is_empty());
        db.put(&Resource::parse("视频 t.me/archives/515 更新"))?;
        assert_eq!(db.search("教程", 0, 0)?.len(), 1);
        db.remove("@devgroup")?;
        assert!(db.search("教程", 0, 0)?.is_empty());
        Ok(())
    })
}
