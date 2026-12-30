use super::*;

// Run explicitly against an isolated schema, never the production catalogue.
#[test]
#[ignore = "local performance probe, requires TEST_DATABASE_URL"]
fn compare_search_paths() -> Result<()> {
    use std::env;
    dotenvy::dotenv().ok();
    crate::tests::with_db("perf", |mut db| {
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
        db.import(&data)?;
        println!("import 2000 {:?}", start.elapsed());
        let start = Instant::now();
        db.import(&data)?;
        println!("repeat 2000 {:?}", start.elapsed());
        // The filler rows are only used to measure read latency.
        let mut c = db.pool.get()?;
        c.batch_execute(
            "INSERT INTO resources(kind,url,title,description)
             SELECT '频道','https://t.me/sample/'||i, '技术分享 '||i,
                 CASE WHEN i%480=0 THEN '机器人开发教程' ELSE '开发日志' END || md5(i::text)
             FROM generate_series(1,48000) i",
        )?;
        c.batch_execute("VACUUM ANALYZE resources")?;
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
                let rows = db.search(q, 0, 0)?;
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
}
