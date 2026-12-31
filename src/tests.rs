use super::*;
use catalog::Resource;
use std::sync::Mutex;

#[derive(Default)]
struct Mock(Mutex<Vec<(String, Value)>>);
#[async_trait::async_trait]
impl Api for Mock {
    async fn call(&self, method: &str, data: Value) -> Result<Value> {
        self.0.lock().unwrap().push((method.into(), data));
        Ok(Value::Null)
    }
}
impl Mock {
    fn last(&self, expected: &str) -> Value {
        let calls = self.0.lock().unwrap();
        let (method, data) = calls.last().unwrap();
        assert_eq!(method, expected);
        data.clone()
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_and_bot() -> Result<()> {
    with_db("bot", exercise).await
}

pub(crate) async fn with_db<F: Future<Output = Result<()>> + Send + 'static>(
    label: &str,
    exercise: impl FnOnce(Catalog) -> F + Send + 'static,
) -> Result<()> {
    use sqlx::{Connection, Executor};
    let config = env::var("TEST_DATABASE_URL")?.parse::<sqlx::postgres::PgConnectOptions>()?;
    let mut conn = sqlx::PgConnection::connect_with(&config).await?;
    let schema = format!("tg_test_{label}_{}", std::process::id());
    conn.execute("CREATE EXTENSION IF NOT EXISTS pg_trgm")
        .await?;
    conn.execute(format!("CREATE SCHEMA {schema}").as_str())
        .await?;
    let db =
        Catalog::connect(config.options([("search_path", format!("{schema},public"))])).await?;
    let pool = db.pool.clone();
    let result = tokio::spawn(async move { exercise(db).await }).await;
    pool.close().await;
    conn.execute(format!("DROP SCHEMA {schema} CASCADE").as_str())
        .await?;
    result?
}

async fn exercise(db: Catalog) -> Result<()> {
    let data = include_str!("../resources.example.json");
    db.import(data).await?;
    db.import(data).await?;
    assert_eq!(db.count().await?, 2);
    assert_eq!(db.search("机器人 API", 2, 0).await?.len(), 1);
    assert!(db.search("Telegram", 1, 0).await?.is_empty());
    assert!(db.import(r#"[{"kind":"新闻","title":"test","url":"@testing"},{"kind":"无效","url":"@invalid","title":"test"}]"#).await.is_err());
    assert_eq!(db.count().await?, 2);
    db.put(&Resource::parse("群组 @BotNews 新标题 !%_ | 测试"))
        .await?;
    assert_eq!(db.search("!%_", 1, 0).await?.len(), 1);
    assert_eq!(db.search("_", 0, 0).await?.len(), 1);
    assert!(db.search("开发", 0, 0).await?.is_empty());
    assert!(db.remove("https://t.me/BOTNEWS").await?);
    let bot = Bot::new(Mock::default(), db, "testbot".into(), vec![8], vec![-42]);
    let msg = |user, text: &str| json!({"update_id":9,"message":{"from":{"id":user},"chat":{"id":user,"type":"private"},"text":text}});
    let add = "/add 视频 @TestChannel Rust <&> | 中文教程";
    bot.handle(&msg(7, add)).await?;
    assert_eq!(bot.db.count().await?, 1);
    bot.handle(&msg(8, add)).await?;
    bot.handle(&msg(7, "rust 教程")).await?;
    assert!(
        bot.api.last("sendMessage")["text"]
            .as_str()
            .unwrap()
            .contains("&lt;&amp;&gt;")
    );
    let post = |id, n| json!({"channel_post":{"chat":{"id":id,"type":"channel","username":"TestChannel"},"message_id":n,"video":{},"caption":format!("Rust 教程 {n}")}});
    bot.handle(&post(-43, 6)).await?;
    assert_eq!(bot.db.count().await?, 2);
    for n in 1..=5 {
        bot.handle(&post(-42, n)).await?;
    }
    let mut edit = post(-42, 1)["channel_post"].clone();
    edit["caption"] = json!("新版 Rust 教程");
    bot.handle(&json!({"edited_channel_post":edit})).await?;
    assert_eq!(bot.db.search("新版", 3, 0).await?.len(), 1);
    bot.handle(&msg(7, "Rust")).await?;
    let keyboard = bot.api.last("sendMessage")["reply_markup"]["inline_keyboard"].clone();
    let data = &keyboard[3][0]["callback_data"];
    assert_eq!(data, "9:0:1");
    let callback = |user| json!({"callback_query":{"id":"x","from":{"id":user},"message":{"message_id":2,"chat":{"id":7}},"data":data}});
    bot.handle(&callback(8)).await?;
    assert!(bot.api.last("answerCallbackQuery")["text"].is_string());
    bot.handle(&callback(7)).await?;
    let page = bot.api.last("editMessageText");
    assert!(page["text"].as_str().unwrap().contains("第 2 页"));
    assert_eq!(
        page["reply_markup"]["inline_keyboard"][3][0]["callback_data"],
        "9:0:0"
    );
    bot.handle(&json!({"inline_query":{"id":"q","from":{"id":7},"query":"rust","offset":"0"}}))
        .await?;
    let response = bot.api.last("answerInlineQuery");
    assert_eq!(response["results"].as_array().unwrap().len(), 5);
    let offset = &response["next_offset"];
    assert!(offset.as_str().unwrap().ends_with(":1"));
    for (user, expected) in [(8, 0), (7, 1)] {
        bot.handle(
            &json!({"inline_query":{"id":"q2","from":{"id":user},"query":"rust","offset":offset}}),
        )
        .await?;
        let answer = bot.api.last("answerInlineQuery");
        let items = answer["results"].as_array().unwrap();
        assert_eq!(items.len(), expected);
        assert!(
            items
                .iter()
                .all(|item| !response["results"].as_array().unwrap().contains(item))
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL, MEILI_URL and MEILI_MASTER_KEY"]
async fn meili_sync_and_fallback() -> Result<()> {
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
    let publisher = engine.clone();
    let result = with_db("meili", move |mut db| async move {
        db.engine = Some(engine.clone());
        let item = Resource::parse("频道 @TestChannel 机器人开发教程");
        db.put(&item).await?;
        db.put(&item).await?;
        assert_eq!(db.sync(false).await?, 1);
        db.put(&item).await?;
        assert_eq!(db.sync(false).await?, 0);
        assert!(db.import(r#"[{"kind":"音乐","title":"test","url":"@testing"},{"kind":"invalid","title":"bad","url":"@testing"}]"#).await.is_err());
        assert_eq!(db.sync(false).await?, 0);
        assert_eq!(engine.search("开发", 2, 0).await?.len(), 1);
        assert_eq!(db.search("教学", 0, 0).await?.len(), 1);
        assert_eq!(db.search("bot", 0, 0).await?.len(), 1);
        assert!(db.search("教学", 3, 0).await?.is_empty());
        db.put(&Resource::parse("群组 @OtherChannel 无关词")).await?;
        assert_eq!(db.search("教学",0,0).await?.len(),1);
        db.remove("@OtherChannel").await?;
        db.sync(false).await?;
        let bad = meili::Meili::new("http://127.0.0.1:1", "fake".into(), index)?;
        db.engine = Some(bad);
        assert_eq!(db.search("机器人", 0, 0).await?.len(), 1);
        db.put(&Resource::parse("视频 @TestChannel Rust 入门")).await?;
        assert!(db.sync(false).await.is_err());
        db.engine = Some(engine.clone());
        assert_eq!(db.search("入门", 3, 0).await?.len(), 1);
        assert_eq!(db.sync(false).await?, 1);
        assert!(engine.search("机器人", 0, 0).await?.is_empty());
        assert_eq!(engine.search("Rust", 3, 0).await?.len(), 1);
        for n in 1..=6 {
            db.put(&Resource::parse(&format!(
                "群组 @TestChannel/{n} Rust 项目"
            ))).await?;
        }
        assert_eq!(db.sync(false).await?, 6);
        assert_eq!(engine.search("Rust", 1, 1).await?.len(), 1);
        assert_eq!(db.sync(true).await?, 7);
        engine.drop_test_index().await?;
        assert_eq!(db.sync(false).await?, 7);
        assert!(db.remove("@TestChannel").await?);
        assert_eq!(db.sync(false).await?, 1);
        assert!(engine.search("Rust", 3, 0).await?.is_empty());
        Ok(())
    }).await;
    let engine = publisher;
    if engine.exists().await? {
        engine.drop_test_index().await?;
    }
    result
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn hot_and_limits() -> Result<()> {
    with_db("hot", move |mut db| async move {
        db.cache = std::sync::Arc::new(cache::Cache::new("", 5, 0)?);
        db.put(&Resource::parse("频道 @RustNews Rust 教程 | 私有词")).await?;
        let mut bot = Bot::new(Mock::default(), db, "testbot".into(), vec![8], vec![]);
        let msg = |user, text: &str| {
            json!({"update_id":user,"message":{
            "from":{"id":user},"chat":{"id":user,"type":"private"},"text":text}})
        };
        for user in [1, 1, 2] {
            bot.handle(&msg(user, "Rust")).await?;
        }
        assert!(bot.db.hot("").await?.is_empty());
        bot.handle(&msg(3, "RUST")).await?;
        for user in 1..=3 {
            bot.handle(&msg(user, "私有词")).await?;
        }
        assert_eq!(bot.db.hot("").await?, vec!["rust"]);
        bot.handle(&msg(8, "/hot")).await?;
        let hot =
            bot.api.last("sendMessage")["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .clone();
        assert_eq!(hot, "hot:rust");
        bot.handle(
            &json!({"update_id":123,"callback_query":{"id":"a","data":hot,
            "message":{"chat":{"id":8},"message_id":22},"from":{"id":8}}}),
        ).await?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("Rust</b> 教程")
        );
        bot.handle(&msg(8, "/metrics")).await?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("平均")
        );
        bot.handle(&msg(2, "/metrics")).await?;
        assert!(
            !bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("平均")
        );
        bot.db.cache = std::sync::Arc::new(cache::Cache::new("", 1, 0)?);
        bot.handle(&msg(5, "Rust")).await?;
        bot.handle(&json!({"callback_query":{"id":"q","from":{"id":5},"message":{"message_id":22,"chat":{"id":5}},"data":"5:2:0"}})).await?;
        assert!(
            bot.api.last("answerCallbackQuery")["text"]
                .as_str()
                .unwrap()
                .contains("频繁")
        );
        bot.handle(&json!({"inline_query":{"from":{"id":5},"id":"i","query":"Rust"}})).await?;
        assert_eq!(bot.api.last("answerInlineQuery")["results"], json!([]));
        bot.handle(&msg(5, "/browse")).await?;
        assert!(
            bot.api.last("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("频繁")
        );
        bot.db.cleanup_votes().await?;
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL and REDIS_URL"]
async fn redis_cache_and_limits() -> Result<()> {
    use std::sync::{Arc, atomic::Ordering::Relaxed};
    dotenvy::dotenv().ok();
    let url = env::var("REDIS_URL")?;
    with_db("redis", move |mut db| async move {
        db.cache = Arc::new(cache::Cache::new(&url, 2, 60)?);
        let first = db.cache.clone();
        let second = cache::Cache::new(&url, 2, 60)?;
        let user = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros() as i64;
        assert!(first.allow(user).await);
        assert!(second.allow(user).await);
        assert!(!first.allow(user).await);
        assert!(second.allow(user + 1).await);
        db.put(&Resource::parse("频道 @DevNews Rust 教程")).await?;
        assert_eq!(db.search("Rust", 0, 0).await?.len(), 1);
        assert_eq!(db.search("Rust", 0, 0).await?.len(), 1);
        assert_eq!(first.metrics.cache_hits.load(Relaxed), 1);
        assert!(db.search("Rust", 1, 0).await?.is_empty());
        assert!(db.search("Rust", 0, 1).await?.is_empty());
        assert_eq!(first.metrics.cache_misses.load(Relaxed), 3);
        assert_eq!(db.search("Rust", 2, 0).await?.len(), 1);
        db.put(&Resource::parse("视频 @morevideos 其他内容"))
            .await?;
        assert_eq!(db.search("Rust", 2, 0).await?.len(), 1);
        assert_eq!(first.metrics.cache_hits.load(Relaxed), 2);
        db.put(&Resource::parse("群组 @DevNews 其他内容")).await?;
        assert!(db.search("Rust", 2, 0).await?.is_empty());
        assert!(db.search("Rust", 0, 0).await?.is_empty());
        db.put(&Resource::parse("群组 @DevNews Rust 教程")).await?;
        assert_eq!(db.search("Rust", 0, 0).await?.len(), 1);
        db.remove("@DevNews").await?;
        assert!(db.search("Rust", 0, 0).await?.is_empty());
        assert_eq!(first.metrics.redis_errors.load(Relaxed), 0);
        db.cache = Arc::new(cache::Cache::new("redis://127.0.0.1:1/", 1, 60)?);
        assert!(db.cache.allow(4).await);
        assert!(!db.cache.allow(4).await);
        db.put(&Resource::parse("频道 @DevNews Rust 教程")).await?;
        assert_eq!(db.search("Rust", 0, 0).await?.len(), 1);
        assert_eq!(db.cache.metrics.redis_errors.load(Relaxed), 1);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn batched_import_and_han_pairs() -> Result<()> {
    with_db("bulk", move |db| async move {
        let mut rows: Vec<_> = (1..=515)
            .map(|n| {
                json!({
                    "kind":"频道","title":format!("课程 {n}"),"url":format!("t.me/Archives/{n}")
                })
            })
            .collect();
        let failed = json!({"kind":"群组","title":"数据库\u{0}错误","url":"@InvalidText"});
        rows.push(failed);
        assert!(db.import(&serde_json::to_string(&rows)?).await.is_err());
        assert_eq!(db.count().await?, 0, "the first 512 must also roll back");
        rows.pop();
        rows.push(json!({"kind":"视频","title":"机器人开发教程","url":"https://t.me/archives/515","description":"Rust 入门"}));
        rows.push(json!({"kind":"群组","title":"教程","url":"@devgroup"}));
        rows.push(json!({"kind":"群组","title":"教程","url":"@DevGroup"}));
        let data = serde_json::to_string(&rows)?;
        assert_eq!(db.import(&data).await?, 518);
        assert_eq!(db.count().await?, 516);
        assert_eq!(db.search("课程", 2, 102).await?.len(), 4);
        assert_eq!(db.search("教程", 0, 0).await?[0].resource.title, "教程");
        assert_eq!(db.search("器人 Rust", 3, 0).await?.len(), 1);
        assert_eq!(db.search("开发 入门", 3, 0).await?.len(), 1);
        assert!(db.search("开教", 0, 0).await?.is_empty());
        assert!(db.search("教程", 2, 0).await?.is_empty());
        db.put(&Resource::parse("视频 t.me/archives/515 更新")).await?;
        assert_eq!(db.search("教程", 0, 0).await?.len(), 1);
        db.remove("@devgroup").await?;
        assert!(db.search("教程", 0, 0).await?.is_empty());
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn durability_and_snapshots() -> Result<()> {
    with_db("queue",|db|async move{
        let bot=Bot::new(Mock::default(),db.clone(),"testbot".into(),vec![88],vec![-42]);
        for (event,name,n) in [("channel_post","OldChannel",1),("edited_channel_post","NewChannel",2)]{
            let u=json!({"update_id":n,(event):{"chat":{"id":-42,"type":"channel","username":name},"message_id":12,"text":"索引样例"}});
            assert_eq!(db.ingest(&[u.clone(),u]).await?,Some(n+1));
            assert!(bot.process_one().await?);
            assert!(!bot.process_one().await?);
        }
        let hits=db.search("索引样例",0,0).await?;
        assert_eq!(hits.len(),1);
        assert_eq!(hits[0].resource.url,"https://t.me/newchannel/12");
        let bad=json!({"update_id":3,"channel_post":{"chat":{"type":"channel","id":-42}}});
        db.ingest(&[bad]).await?;
        for _ in 0..6{
            sqlx::query("UPDATE inbox SET available=now() WHERE id=3").execute(&db.pool).await?;
            assert!(bot.process_one().await?);
        }
        assert_eq!(db.replay(Some(3)).await?,1);
        for n in 1..=6{db.put(&Resource::parse(&format!("群组 @Projects/{n} 分页实验 {n}"))).await?;}
        let page=db.snapshot(200,0,0,4,4,"分页实验").await?.unwrap();
        db.put(&Resource::parse("群组 @Projects/7 分页实验 7")).await?;
        assert!(db.session(200,4,5).await?.is_none());
        let next=db.snapshot(200,0,1,4,4,"分页实验").await?.unwrap();
        assert_eq!(page[5].id,next[0].id);
        assert_eq!(db.search("分頁實驗",0,0).await?.len(),6);
        db.command(4,"/submit","视频 @devvideo 提交示例",false,false).await?;
        assert!(db.search("提交示例",0,0).await?.is_empty());
        db.command(88,"/approve","1",false,true).await?;
        assert_eq!(db.search("提交示例",0,0).await?.len(),1);
        db.command(4,"/report","@devvideo 无效",false,false).await?;
        db.command(88,"/approve","2",true,true).await?;
        assert!(db.search("提交示例",0,0).await?.is_empty());
        db.command(4,"/history","on",false,false).await?;
        db.record_vote("分页",4,&page).await?;
        assert_eq!(db.command(4,"/history","",false,false).await?.unwrap(),"分页");
        db.command(4,"/history","off",false,false).await?;
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM history").fetch_one(&db.pool).await?,0);
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn public_channel_export() -> Result<()> {
    with_db("export",|db|async move{
        let chat=-1_000_000_000_042;
        let data=json!({"type":"public_channel","id":42,"messages":[
            {"type":"service","id":10},
            {"type":"message","id":11,"photo":"omitted","text":["示例",{"text":"相片"}],"date_unixtime":"1700000000"},
            {"type":"message","id":12,"media_type":"audio_file","title":"背景音乐","text":""}
        ]});
        let raw=data.to_string();
        assert!(db.import_history(&raw,&[chat]).await.is_err());
        db.source(chat,Some("verified"),"授权频道",None,500).await?;
        assert!(db.import_history(&raw,&[]).await.is_err());
        assert_eq!(db.import_history(&raw,&[chat]).await?,2);
        assert_eq!(db.import_history(&raw,&[chat]).await?,0);
        assert_eq!(db.search("示例相片",8,0).await?[0].resource.url,"https://t.me/verified/11");
        assert_eq!(db.search("背景音乐",4,0).await?.len(),1);
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_links_need_review() -> Result<()> {
    with_db("links", |db| async move {
        db.put(&Resource::parse("群组 @directory 目录")).await?;
        db.put(&Resource::parse("频道 @publicpost/2 公开帖子"))
            .await?;
        let bot = Bot::new(Mock::default(), db.clone(), "test".into(), vec![], vec![]);
        for n in 1..=3 {
            bot.check_links().await?;
            assert_eq!(bot.api.last("getChat")["chat_id"], "@directory");
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM moderation WHERE state='pending'")
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(count, i64::from(n == 3));
            sqlx::query("UPDATE link_checks SET checked=now()-interval '2 days'")
                .execute(&db.pool)
                .await?;
        }
        assert_eq!(db.count().await?, 2);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn forward_public_channels() -> Result<()> {
    struct ChatApi(Mock);
    #[async_trait::async_trait]
    impl Api for ChatApi {
        async fn call(&self, method: &str, data: Value) -> Result<Value> {
            if method == "getChat" {
                let name = data["chat_id"].as_str().unwrap().trim_start_matches('@');
                return Ok(
                    json!({"id":-42,"type":if name=="notchannel" {"supergroup"} else {"channel"},
                   "username":name,"title":format!("公开频道 {name}"),"description":"已核验简介"}),
                );
            }
            self.0.call(method, data).await
        }
    }
    with_db("forward",|db|async move{
        let bot=Bot::new(ChatApi(Mock::default()),db.clone(),"testbot".into(),vec![8],vec![]);
        let msg=|actor,name:&str|json!({"update_id":7,"message":{
            "from":{"id":actor},"chat":{"id":actor,"type":"private"},
            "photo":[{}],"forward_origin":{"type":"channel","chat":{"type":"channel","id":-42,"username":name},"message_id":200}
        }});
        let mut group=msg(8,"example");
        group["message"]["chat"]["type"]=json!("group");
        bot.handle(&group).await?;
        let mut spoof=msg(8,"example");
        spoof["message"]["forward_origin"]["chat"]["id"]=json!(-99);
        bot.handle(&spoof).await?;
        bot.handle(&msg(8,"notchannel")).await?;
        assert_eq!(db.count().await?,0);
        bot.handle(&msg(8,"Example")).await?;
        assert!(bot.api.0.last("sendMessage")["text"].as_str().unwrap().contains("已收录"));
        bot.handle(&msg(8,"EXAMPLE")).await?;
        assert_eq!(db.count().await?,2);
        assert_eq!(db.search("已核验简介",2,0).await?[0].resource.url,"https://t.me/example");
        bot.handle(&json!({"update_id":10,"message":{"from":{"id":8},"chat":{"id":8,"type":"private"},
            "forward_origin":{"type":"user"},"text":"/del @example",
            "entities":[{"type":"text_link","url":"https://t.me/OtherChan/123"},
                        {"type":"text_link","url":"https://t.me/OtherChan/456"}]}})).await?;
        assert_eq!(db.count().await?,3);
        bot.handle(&msg(9,"ThirdChan")).await?;
        bot.handle(&msg(9,"ThirdChan")).await?;
        assert_eq!(db.count().await?,3);
        assert!(db.command(9,"/approve","1",false,true).await.is_err());
        db.command(8,"/approve","1",true,true).await?;
        assert_eq!(db.count().await?,4);
        db.command(8,"/del","@ThirdChan",true,true).await?;
        bot.handle(&msg(8,"ThirdChan")).await?;
        assert_eq!(db.count().await?,3);
        // Telegram message ID is the channel's post ID, never the private chat ID.
        let mut video=msg(8,"Example");
        video["message"].as_object_mut().unwrap().remove("photo");
        video["message"]["forward_origin"]["message_id"]=json!(450);
        video["message"]["message_id"]=json!(999);
        video["message"]["video"]=json!({"duration":93});
        video["message"]["caption"]=json!("星空入门 & <教程>");
        bot.handle(&video).await?;
        bot.handle(&video).await?;
        let videos=db.search("星空",3,0).await?;
        assert_eq!(videos.len(),1);
        assert_eq!(videos[0].resource.url,"https://t.me/example/450");
        assert!(videos[0].resource.title.starts_with("[1:33]"));
        db.command(8,"/del","https://t.me/example/450",true,true).await?;
        bot.handle(&video).await?;
        assert!(db.search("星空",3,0).await?.is_empty());
        for n in 0..10 {
            bot.handle(&msg(9,&format!("sample{n}"))).await?;
        }
        assert!(bot.api.0.last("sendMessage")["text"].as_str().unwrap().contains("10 条"));
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM moderation").fetch_one(&db.pool).await?,10);
        assert!(db.command(9,"/submit","频道 @onemore 多余",false,false).await.is_err());
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn grouped_keyword_results() -> Result<()> {
    with_db("grouped", |db| async move {
        db.put(&Resource::parse("频道 @SpaceLab 宇宙学堂")).await?;
        db.put(&Resource::parse("视频 t.me/SpaceLab/25 月球摄影 | 相机参数")).await?;
        for n in 1..=7 {
            db.put(&Resource::parse(&format!("新闻 t.me/SpaceLab/{n} 月球 | 第{n}期"))).await?;
        }
        let bot=Bot::new(Mock::default(),db.clone(),"searchbot".into(),vec![],vec![]);
        let query = |id| json!({"update_id":id,"message":{"from":{"id":11},"chat":{"id":11,"type":"private"},"text":"月球"}});
        bot.handle(&query(987)).await?;
        let answer=bot.api.last("sendMessage");
        let text=answer["text"].as_str().unwrap();
        for segment in ["📢 相关频道","宇宙学堂","🎬 相关视频","https://t.me/spacelab/25","📄 相关内容","@spacelab"] {
            assert!(text.contains(segment),"{text}");
        }
        let keyboard=answer["reply_markup"]["inline_keyboard"].as_array().unwrap();
        let channel_id:i64=sqlx::query_scalar("SELECT id FROM resources WHERE kind='频道'").fetch_one(&db.pool).await?;
        assert_eq!(keyboard.last().unwrap()[0]["callback_data"],format!("open:{channel_id}"));
        let page1=db.snapshot(987,0,0,11,11,"月球").await?.unwrap();
        let page2=db.snapshot(987,0,1,11,11,"月球").await?.unwrap();
        assert_eq!(page2.len(),4);
        assert!(page1[..5].iter().all(|h|page2.iter().all(|v|v.id!=h.id)));
        let channels=db.snapshot(987,2,0,11,11,"月球").await?.unwrap();
        assert_eq!(channels.len(),1);
        assert_eq!(channels[0].id,channel_id);
        let videos=db.snapshot(987,3,0,11,11,"月球").await?.unwrap();
        assert_eq!(videos.len(),1);
        assert_eq!(videos[0].resource.url,"https://t.me/spacelab/25");
        let named=db.snapshot(990,0,0,11,11,"宇宙学堂").await?.unwrap();
        assert!(named.iter().any(|hit|hit.resource.kind=="视频"));
        let named_videos=db.snapshot(990,3,0,11,11,"宇宙学堂").await?.unwrap();
        assert_eq!(named_videos.len(),1);
        assert_eq!(named_videos[0].resource.url,"https://t.me/spacelab/25");
        sqlx::query("UPDATE resources SET active=false,blocked=true WHERE id=$1").bind(channel_id).execute(&db.pool).await?;
        bot.handle(&query(988)).await?;
        assert!(!bot.api.last("sendMessage")["text"].as_str().unwrap().contains("宇宙学堂"));
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn gambling_filter() -> Result<()> {
    with_db("gambling", |db| async move {
        let batch = json!([
            {"kind":"频道","url":"@blockedchan","title":"真人百 家 樂"},
            {"kind":"图片","url":"@blockedchan/3","title":"看这里"},
            {"kind":"视频","url":"@dailynews/5","title":"警方通报赌博案"},
            {"kind":"视频","url":"@dailynews/6","title":"棋牌","description":"首充送彩金"}
        ]);
        assert_eq!(db.import(&batch.to_string()).await?, 1);
        assert_eq!(db.search("警方", 0, 0).await?.len(), 1);
        assert!(
            db.command(1, "/add", "频道 @test1 博彩", true, true)
                .await
                .is_err()
        );
        assert!(
            db.command(1, "/submit", "频道 @test2 賭場", false, false)
                .await
                .is_err()
        );
        let bot = Bot::new(Mock::default(), db, "testbot".into(), vec![8], vec![-42]);
        let mut m = json!({"chat":{"id":-42,"type":"channel","username":"dailynews"},
            "message_id":9,"caption":"正常节目","video":{}});
        bot.handle(&json!({"channel_post":m})).await?;
        assert_eq!(bot.db.count().await?, 2);
        m["caption_entities"] = json!([{"type":"text_link","url":"https://casino.example"}]);
        bot.handle(&json!({"edited_channel_post":m})).await?;
        assert_eq!(bot.db.count().await?, 1);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO resources(kind,url,title,description)
            VALUES ('频道','https://t.me/olditem','旧记录','網路賭博') RETURNING id",
        )
        .fetch_one(&bot.db.pool)
        .await?;
        assert!(bot.db.search("旧记录", 0, 0).await?.is_empty());
        assert!(bot.db.suggest("旧记录").await?.is_empty());
        assert!(bot.db.by_ids(&[id], 0).await?.is_empty());
        assert!(
            bot.db
                .command(1, "/report", "@olditem 赌博", false, false)
                .await
                .is_ok()
        );
        Ok(())
    })
    .await
}
