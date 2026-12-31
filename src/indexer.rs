use crate::catalog::{Catalog, simplify};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sqlx::Row;
use std::{sync::atomic::Ordering::Relaxed, time::Duration};

impl Catalog {
    pub async fn sync(&self, reindex: bool) -> Result<usize> {
        let engine = self.engine.as_ref().context("请配置 MEILI_URL")?;
        let missing = !engine.exists().await?;
        if missing || reindex {
            sqlx::query("INSERT INTO search_outbox(resource_id) SELECT id FROM resources ON CONFLICT DO NOTHING").execute(&self.pool).await?;
        }
        engine.configure(missing, &self.settings().await).await?;
        self.drain().await
    }

    async fn drain(&self) -> Result<usize> {
        let engine = self.engine.as_ref().context("请配置 MEILI_URL")?;
        let mut total = 0;
        loop {
            // The single statement commits the lease before any HTTP request.
            let batch=sqlx::query("WITH next AS (
                SELECT resource_id FROM search_outbox WHERE available<=now()
                ORDER BY attempts,revision LIMIT 256 FOR UPDATE SKIP LOCKED
            ), claimed AS (
                UPDATE search_outbox q SET available=now()+interval '3 minutes'
                FROM next WHERE next.resource_id=q.resource_id
                RETURNING q.resource_id,q.revision,q.attempts
            ) SELECT c.*,r.kind,r.url,r.title,r.description,(extract(epoch FROM r.updated)*1000000)::bigint AS ts
              FROM claimed c LEFT JOIN resources r ON c.resource_id=r.id AND r.active")
                .fetch_all(&self.pool).await?;
            if batch.is_empty() {
                return Ok(total);
            }
            let mut docs = vec![];
            let mut deletes = vec![];
            let mut revisions = vec![];
            let mut ids = vec![];
            for row in batch {
                let id = row.get::<i64, _>("resource_id");
                ids.push(id);
                revisions.push(row.get::<i64, _>("revision"));
                if let Some(kind) = row.get::<Option<String>, _>("kind") {
                    let title = row.get::<String, _>("title");
                    let desc = row.get::<String, _>("description");
                    let url = row.get::<String, _>("url");
                    if crate::gambling::matches([title.as_str(), &desc, &url]) {
                        deletes.push(id);
                        continue;
                    }
                    docs.push(json!({"id":id,"kind":kind,"title":simplify(&title),"description":simplify(&desc),
                        "username":url.trim_start_matches("https://t.me/"),
                        "updated":row.get::<i64,_>("ts")}));
                } else {
                    deletes.push(id)
                }
            }
            let result: Result<()> = async {
                ensure!(engine.exists().await?, "搜索索引丢失");
                engine.apply(&docs, &deletes).await
            }
            .await;
            let mut tx = self.pool.begin().await?;
            if result.is_ok() {
                sqlx::query("DELETE FROM search_outbox WHERE revision=ANY($1)")
                    .bind(&revisions)
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query("UPDATE search_outbox SET attempts=attempts+1,
                  available=CASE WHEN attempts>=7 THEN NULL ELSE now()+least(60,power(2,attempts))*interval '1 second' END
                  WHERE revision=ANY($1)").bind(&revisions).execute(&mut *tx).await?;
            }
            // An edit during publication supersedes our lease but remains queued.
            sqlx::query("UPDATE search_outbox SET available=now() WHERE resource_id=ANY($1) AND NOT revision=ANY($2)")
                .bind(ids).bind(&revisions).execute(&mut *tx).await?;
            tx.commit().await?;
            result?;
            total += revisions.len();
        }
    }

    pub fn start_worker(&self) {
        if self.engine.is_none() {
            return;
        }
        let db = self.clone();
        tokio::spawn(async move {
            let mut ready = false;
            let mut delay = 1;
            let mut check = tokio::time::Instant::now();
            loop {
                if check.elapsed() >= Duration::from_secs(60) {
                    ready = ready && db.engine.as_ref().unwrap().exists().await.unwrap_or(false);
                    check = tokio::time::Instant::now();
                }
                match if ready {
                    db.drain().await
                } else {
                    db.sync(false).await
                } {
                    Ok(_) => {
                        ready = true;
                        delay = 1;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Err(e) => {
                        db.cache.metrics.sync_errors.fetch_add(1, Relaxed);
                        eprintln!("索引同步失败：{e}");
                        ready = false;
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        delay = (delay * 2).min(60);
                    }
                }
            }
        });
    }
}
