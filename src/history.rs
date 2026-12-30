use crate::{Catalog, bot::channel_post, catalog::normalize_url};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

fn plain_text(value: &Value) -> String {
    if let Some(parts) = value.as_array() {
        parts
            .iter()
            .filter_map(|p| p.as_str().or_else(|| p["text"].as_str()))
            .collect()
    } else {
        value.as_str().unwrap_or("").to_owned()
    }
}

impl Catalog {
    // Use the current, verified public username. An export must never rename a channel
    // or replace a newer live edit, a moderation decision or an existing resource.
    pub async fn import_history(&self, raw: &str, allowed: &[i64]) -> Result<u64> {
        let export: Value = serde_json::from_str(raw)?;
        ensure!(
            export["type"] == "public_channel",
            "仅支持单个公开频道的 Telegram Desktop JSON 导出"
        );
        let id = export["id"].as_i64().context("缺少频道 ID")?;
        ensure!((1..1_000_000_000_000).contains(&id), "频道 ID 无效");
        let chat = -1_000_000_000_000 - id;
        ensure!(allowed.contains(&chat), "频道不在 CHANNEL_IDS 中");
        let messages = export["messages"].as_array().context("缺少 messages")?;
        let mut tx = self.pool.begin().await?;
        let (name,title):(String,String)=sqlx::query_as(
            "SELECT username,coalesce(title,username) FROM sources WHERE chat_id=$1 AND username IS NOT NULL AND NOT paused FOR SHARE"
        ).bind(chat).fetch_optional(&mut *tx).await?.context("请先用机器人登记该公开频道，确认采集未暂停")?;
        let base = normalize_url(&format!("@{name}"))?;
        let mut total = 0;
        for chunk in messages.chunks(512) {
            let mut rows = Vec::new();
            for m in chunk {
                if m["type"] != "message" {
                    continue;
                }
                let post = m["id"]
                    .as_i64()
                    .filter(|n| (1..=i64::from(i32::MAX)).contains(n))
                    .context("帖子编号无效")?;
                let mut data = json!({"chat":{"username":name,"title":title},"message_id":post});
                let text = plain_text(&m["text"]);
                if !text.trim().is_empty() {
                    data["text"] = json!(text);
                }
                let media = match m["media_type"].as_str() {
                    Some("video_file" | "video_message") => Some("video"),
                    Some("audio_file" | "voice_message") => Some("audio"),
                    _ if m.get("photo").is_some() => Some("photo"),
                    _ if m.get("file").is_some() => Some("document"),
                    _ => None,
                };
                if let Some(key) = media {
                    data[key] = json!({"title":m["title"],"file_name":m["file_name"]});
                }
                if let Some(r) = channel_post(&data) {
                    rows.push(json!({"post":post,"kind":r.kind,"title":r.title,"description":r.description,
                        "stamp":m["date_unixtime"].as_str().and_then(|v|v.parse::<i64>().ok()).filter(|s|(1..4102444800).contains(s))}));
                }
            }
            total+=sqlx::query("INSERT INTO resources(chat_id,post_id,url,kind,title,description,updated)
                SELECT $1,post,$2 || '/' || post::text,kind,title,description,least(now(),to_timestamp(stamp))
                FROM jsonb_to_recordset($3) AS r(post bigint,kind text,title text,description text,stamp bigint)
                ON CONFLICT DO NOTHING").bind(chat).bind(&base).bind(json!(rows)).execute(&mut *tx).await?.rows_affected();
        }
        sqlx::query("INSERT INTO audit(action,target) VALUES('import-history',$1)")
            .bind(format!("{chat} {total}"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(total)
    }
}
