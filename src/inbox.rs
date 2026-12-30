use crate::{
    Catalog,
    bot::{Api, Bot},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::Row;
use std::{sync::Arc, time::Duration};
use tokio::time::sleep;

#[derive(Debug)]
pub struct Retry(pub u64);
impl std::fmt::Display for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Telegram 请求限流 {} 秒", self.0)
    }
}
impl std::error::Error for Retry {}

impl Catalog {
    pub async fn ingest(&self, updates: &[Value]) -> Result<Option<i64>> {
        let mut tx = self.pool.begin().await?;
        let mut next = None;
        for u in updates {
            let id = u["update_id"].as_i64().context("缺少 update_id")?;
            let lane = [
                "/channel_post/chat/id",
                "/edited_channel_post/chat/id",
                "/callback_query/message/chat/id",
                "/message/chat/id",
                "/inline_query/from/id",
            ]
            .iter()
            .find_map(|p| u.pointer(p).and_then(Value::as_i64))
            .unwrap_or(id);
            sqlx::query(
                "INSERT INTO inbox(id,lane,payload) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .bind(lane)
            .bind(u)
            .execute(&mut *tx)
            .await?;
            next = Some(id + 1)
        }
        tx.commit().await?;
        Ok(next)
    }
    pub async fn replay(&self, id: Option<i64>) -> Result<u64> {
        let statement = if id.is_none() {
            "UPDATE search_outbox SET attempts=0,available=now() WHERE available IS NULL AND $1::bigint IS NULL"
        } else {
            "UPDATE inbox SET attempts=0,available=now() WHERE available IS NULL AND payload IS NOT NULL AND id=$1"
        };
        Ok(sqlx::query(statement)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}

impl<A: Api + 'static> Bot<A> {
    pub async fn process_one(&self) -> Result<bool> {
        let claimed = sqlx::query(
            "WITH picked AS (
            SELECT i.id FROM inbox i WHERE payload IS NOT NULL AND available<=now()
              AND NOT EXISTS(SELECT FROM inbox b WHERE b.lane=i.lane AND b.id<i.id
                  AND b.available IS NOT NULL AND b.payload IS NOT NULL)
            ORDER BY i.id LIMIT 1 FOR UPDATE OF i SKIP LOCKED)
            UPDATE inbox SET available=now()+interval '2 minutes',attempts=attempts+1
            FROM picked WHERE inbox.id=picked.id RETURNING inbox.id,payload,attempts",
        )
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(row) = claimed else { return Ok(false) };
        let id = row.get::<i64, _>("id");
        let attempts = row.get::<i32, _>("attempts");
        let data = row.get::<Value, _>("payload");
        let result = match tokio::time::timeout(Duration::from_secs(90), self.handle(&data)).await {
            Ok(v) => v,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = result {
            let delay = e
                .downcast_ref::<Retry>()
                .map_or(2u64.pow(attempts.min(6) as u32), |r| r.0);
            let reason = if e.is::<sqlx::Error>() {
                "database"
            } else if e.is::<Retry>() {
                "rate-limit"
            } else {
                "handler"
            };
            sqlx::query(
                "UPDATE inbox SET last_error=$2,available=CASE WHEN attempts>=6 THEN NULL
                ELSE now()+$3::float8*interval '1 second' END WHERE id=$1",
            )
            .bind(id)
            .bind(reason)
            .bind(delay as f64)
            .execute(&self.db.pool)
            .await?;
            eprintln!("更新 {id} 第 {attempts} 次处理失败，原因 {reason}");
        } else {
            sqlx::query("UPDATE inbox SET payload=NULL,last_error=NULL,available=NULL WHERE id=$1")
                .bind(id)
                .execute(&self.db.pool)
                .await?;
        }
        Ok(true)
    }

    pub fn launch(self: Arc<Self>, workers: usize) {
        let db = self.db.clone();
        tokio::spawn(async move {
            loop {
                if let Ok((dead,pending))=sqlx::query_as::<_,(i64,i64)>("SELECT
                    (SELECT count(*) FROM search_outbox WHERE available IS NULL)+
                    count(*) FILTER(WHERE available IS NULL),count(*) FILTER(WHERE available IS NOT NULL)
                    FROM inbox WHERE payload IS NOT NULL").fetch_one(&db.pool).await{
                    db.cache.metrics.dead.store(dead as u64,std::sync::atomic::Ordering::Relaxed);
                    db.cache.metrics.backlog.store(pending as u64,std::sync::atomic::Ordering::Relaxed);
                }
                sleep(Duration::from_secs(15)).await
            }
        });
        let wake = Arc::new(tokio::sync::Notify::new());
        for _ in 0..workers {
            let bot = self.clone();
            let wake = wake.clone();
            tokio::spawn(async move {
                loop {
                    match bot.process_one().await {
                        Ok(true) => continue,
                        Ok(false) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), wake.notified()).await;
                        }
                        Err(e) => {
                            eprintln!("队列错误：{e}");
                            sleep(Duration::from_secs(2)).await
                        }
                    }
                }
            });
        }
        let bot = self.clone();
        tokio::spawn(async move {
            let mut offset = 0;
            let mut delay = 1;
            loop {
                let result:Result<()>=async{
                    let data=bot.api.call("getUpdates",json!({"offset":offset,"timeout":30,"limit":50,
                        "allowed_updates":["message","callback_query","inline_query","channel_post","edited_channel_post"]})).await?;
                    let updates=data.as_array().context("Telegram 返回格式无效")?;
                    if !updates.is_empty() && let Some(next)=bot.db.ingest(updates).await?{
                        offset=next;
                        wake.notify_waiters();
                    }
                    Ok(())
                }.await;
                if let Err(e) = result {
                    eprintln!("轮询或入队失败：{e}");
                    sleep(Duration::from_secs(
                        e.downcast_ref::<Retry>().map_or(delay, |r| r.0),
                    ))
                    .await;
                    delay = (delay * 2).min(30);
                } else {
                    delay = 1;
                }
            }
        });
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.maintenance().await {
                    eprintln!("维护任务失败：{e}")
                }
                sleep(Duration::from_secs(3600)).await;
            }
        });
    }

    async fn maintenance(&self) -> Result<()> {
        self.db.cleanup_votes().await?;
        for &id in &self.channels {
            let params = json!({"chat_id":id});
            match self.api.call("getChat", params.clone()).await {
                Ok(chat) => {
                    let members = self
                        .api
                        .call("getChatMemberCount", params)
                        .await
                        .ok()
                        .and_then(|v| v.as_i64())
                        .unwrap_or(-1);
                    self.db
                        .source(
                            id,
                            chat["username"].as_str(),
                            chat["title"].as_str().unwrap_or(""),
                            None,
                            members,
                        )
                        .await?;
                }
                Err(_) => {
                    sqlx::query("UPDATE sources SET failures=failures+1 WHERE chat_id=$1")
                        .bind(id)
                        .execute(&self.db.pool)
                        .await?;
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
        self.check_links().await
    }

    pub(crate) async fn check_links(&self) -> Result<()> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT r.id,r.url FROM resources r LEFT JOIN link_checks c ON c.resource_id=r.id
             WHERE r.active AND r.kind IN ('频道','群组') AND r.url ~ '^https://t[.]me/[a-z0-9_]+$'
               AND (c.checked IS NULL OR c.checked < now()-interval '1 day')
             ORDER BY c.checked NULLS FIRST,r.id LIMIT 20",
        )
        .fetch_all(&self.db.pool)
        .await?;
        for (id, url) in rows {
            let username = url.trim_start_matches("https://t.me/");
            let found = match self
                .api
                .call("getChat", json!({"chat_id":format!("@{username}")}))
                .await
            {
                Ok(chat) => chat["id"].is_i64(),
                Err(e) if e.to_string().contains("chat not found") => false,
                // Ignore network errors and throttling. Neither indicates a broken link.
                Err(_) => break,
            };
            sqlx::query(
                "WITH checked AS (
                    INSERT INTO link_checks(resource_id,failures)
                    SELECT id,CASE WHEN $2 THEN 0 ELSE 1 END FROM resources WHERE id=$1 AND url=$3 AND active
                    ON CONFLICT(resource_id) DO UPDATE SET checked=now(),
                      failures=CASE WHEN $2 THEN 0 ELSE link_checks.failures+1 END
                    RETURNING failures)
                 INSERT INTO moderation(actor,action,url,detail)
                 SELECT 0,'/report',$3,to_jsonb('连续三次未找到该公开群组或频道，请核实'::text)
                 FROM checked WHERE failures=3 ON CONFLICT DO NOTHING"
            ).bind(id).bind(found).bind(&url).execute(&self.db.pool).await?;
            sleep(Duration::from_millis(250)).await;
        }
        Ok(())
    }
}
