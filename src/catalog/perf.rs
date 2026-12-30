use super::*;
use serde_json::json;
use sqlx::Executor;

// Run explicitly against an isolated schema, never the production catalogue.
#[tokio::test]
#[ignore = "local performance probe, requires TEST_DATABASE_URL"]
async fn compare_search_paths() -> Result<()> {
    use std::env;
    dotenvy::dotenv().ok();
    crate::tests::with_db("perf", move |mut db| async move {
        let data = serde_json::to_string(
            &(1..=2000)
                .map(|n| {
                    json!({
                        "kind":"频道",
                        "title":format!("公开项目第 {n} 期"),
                        "url":format!("https://t.me/archives/{n}")
                    })
                })
                .collect::<Vec<_>>(),
        )?;
        let start = Instant::now();
        db.import(&data).await?;
        println!("import 2000 {:?}", start.elapsed());
        let start = Instant::now();
        db.import(&data).await?;
        println!("repeat 2000 {:?}", start.elapsed());
        // The filler rows are only used to measure read latency.
        let mut c = db.pool.acquire().await?;
        c.execute(
            "INSERT INTO resources(kind,url,title,description)
             SELECT '频道','https://t.me/sample/'||i, '技术分享 '||i,
                 CASE WHEN i%480=0 THEN '机器人开发教程' ELSE '开发日志' END || md5(i::text)
             FROM generate_series(1,48000) i",
        )
        .await?;
        c.execute("VACUUM ANALYZE resources").await?;
        drop(c);
        for (name, q) in [
            ("short", "教程"),
            ("long", "机器人"),
            ("browse", ""),
            ("cached", "教程"),
        ] {
            if name == "cached" {
                let Some(url) = env::var("REDIS_URL").ok().filter(|u| !u.is_empty()) else {
                    continue;
                };
                db.cache = Arc::new(Cache::new(&url, 30, 60)?);
            }
            let mut times = Vec::new();
            for i in 0..55 {
                let t = Instant::now();
                let rows = db.search(q, 0, 0).await?;
                ensure!(rows.len() == PAGE + 1, "unexpected matches");
                if i >= 5 {
                    times.push(t.elapsed().as_micros());
                }
            }
            times.sort();
            if name == "cached" {
                ensure!(
                    db.cache.metrics.cache_hits.load(Relaxed) >= 50,
                    "Redis 缓存未命中"
                );
            }
            println!("{name} p50={}us p95={}us", times[24], times[47]);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit TG_LOAD_TEST=1, isolated PostgreSQL"]
async fn million_rows() -> Result<()> {
    if std::env::var("TG_LOAD_TEST").as_deref() != Ok("1") {
        return Ok(());
    }
    crate::tests::with_db("million",|db|async move{
        let mut conn=db.pool.acquire().await?;
        // Only the disposable benchmark tables use unlogged storage.
        let namespace:String=sqlx::query_scalar("SELECT current_schema()::text").fetch_one(&mut *conn).await?;
        ensure!(namespace==format!("tg_test_million_{}",std::process::id()),"isolated schema required");
        conn.execute("ALTER TABLE opens SET UNLOGGED").await?;
        conn.execute("ALTER TABLE resources SET UNLOGGED").await?;
        conn.execute("ALTER TABLE resources DISABLE TRIGGER USER").await?;
        for i in 0..20{
            sqlx::query("INSERT INTO resources(kind,url,title,description)
              SELECT '频道','https://t.me/sample/'||n,'频道 '||n,CASE WHEN n%5000=0 THEN '机器人开发教程' ELSE '主题' END
              FROM generate_series($1::integer,$2::integer) n").bind(i*50000+1).bind((i+1)*50000).execute(&mut *conn).await?;
        }
        conn.execute("ALTER TABLE resources ENABLE TRIGGER USER").await?;
        conn.execute("VACUUM ANALYZE resources").await?;
        drop(conn);
        assert_eq!(db.count().await?,1_000_000);
        let mut jobs=tokio::task::JoinSet::new();
        let start=Instant::now();
        for n in 0..16{
            let db=db.clone();
            jobs.spawn(async move{
                let mut micros=vec![];
                for i in 0..20{
                    let t=Instant::now();
                    let hits=db.search(["教程","机器人",""][(i+n)%3],0,0).await?;
                    ensure!(hits.len()==PAGE+1,"load results");
                    micros.push(t.elapsed().as_micros());
                }
                Ok::<_,anyhow::Error>(micros)
            });
        }
        let mut samples=vec![];
        while let Some(job)=jobs.join_next().await{samples.extend(job??);}
        samples.sort();
        println!("1M rows,16 tasks,320 queries {:.1} qps p50={}us p95={}us",320./start.elapsed().as_secs_f64(),samples[159],samples[303]);
        Ok(())
    }).await
}
