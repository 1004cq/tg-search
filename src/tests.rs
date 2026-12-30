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

fn with_db(label: &str, exercise: impl FnOnce(Catalog) -> Result<()>) -> Result<()> {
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
    bot.handle(&json!({"inline_query":{"id":"q","query":"rust","offset":"0"}}))?;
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
