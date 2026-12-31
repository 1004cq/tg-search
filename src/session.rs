use crate::catalog::{Catalog, Hit, PAGE};
use anyhow::Result;
use std::collections::HashSet;

// Reserve a slot for each type without dropping or duplicating the other ranked hits.
fn balance_first_page(hits: &mut [Hit]) {
    let mut seen = [false; 3];
    let mut selected = 0;
    for i in 0..hits.len() {
        let group = match hits[i].resource.kind.as_str() {
            "频道" => 0,
            "视频" => 1,
            _ => 2,
        };
        if !seen[group] {
            seen[group] = true;
            hits[selected..=i].rotate_right(1);
            selected += 1;
            if selected == seen.len() {
                break;
            }
        }
    }
}

impl Catalog {
    // Match posts back to actual visible directory entries using their canonical URL.
    async fn source_channels(&self, hits: &[Hit]) -> Result<Vec<Hit>> {
        let mut urls = Vec::new();
        let mut seen = HashSet::new();
        for hit in hits {
            if let Some((base, id)) = hit.resource.url.rsplit_once('/')
                && id.parse::<u32>().is_ok()
                && seen.insert(base)
            {
                urls.push(base);
            }
        }
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = sqlx::query_scalar("SELECT r.id FROM unnest($1::text[]) WITH ORDINALITY AS link(url,ord)
            JOIN resources r ON r.url=link.url WHERE r.active AND NOT r.blocked AND r.kind='频道' ORDER BY ord")
            .bind(urls).fetch_all(&self.pool).await?;
        self.by_ids(&ids, 2).await
    }

    // Manual imports can omit the channel name from a post's caption. For
    // an exact channel name, use the indexed username and verify each URL.
    async fn posts_by_channel(&self, q: &str, channels: &[Hit], kind: usize) -> Result<Vec<Hit>> {
        let Some(channel) = channels.iter().find(|h| {
            h.resource.kind == "频道" && h.resource.title.to_lowercase() == q.to_lowercase()
        }) else {
            return Ok(Vec::new());
        };
        let base = &channel.resource.url;
        let Some(name) = base
            .strip_prefix("https://t.me/")
            .filter(|name| !name.contains('/'))
        else {
            return Ok(Vec::new());
        };
        let prefix = format!("{base}/");
        Ok(self
            .window(name, kind, 0, 100)
            .await?
            .into_iter()
            .filter(|h| h.resource.url.starts_with(&prefix))
            .take(20)
            .collect())
    }

    async fn enrich_results(&self, q: &str, kind: usize, chunk: &mut Vec<Hit>) -> Result<()> {
        if kind == 0 && !chunk.is_empty() {
            // A frequent term can saturate the general search with a single category.
            if chunk.len() == 100 {
                for (index, label) in [(2, "频道"), (3, "视频")] {
                    if !chunk.iter().any(|h| h.resource.kind == label) {
                        chunk.extend(self.window(q, index, 0, PAGE).await?);
                    }
                }
            }
            if chunk.iter().all(|h| h.resource.kind == "频道") {
                chunk.extend(self.posts_by_channel(q, chunk, 0).await?);
            }
            if !chunk.iter().any(|h| h.resource.kind == "频道") {
                chunk.extend(self.source_channels(chunk).await?.into_iter().take(PAGE));
            }
            balance_first_page(chunk);
        } else if kind == 2 && chunk.len() < 100 {
            let matches = self.window(q, 0, 0, 100).await?;
            chunk.extend(self.source_channels(&matches).await?);
        } else if kind == 3 && chunk.is_empty() {
            let channels = self.window(q, 2, 0, PAGE).await?;
            chunk.extend(self.posts_by_channel(q, &channels, kind).await?);
        }
        Ok(())
    }

    pub async fn session(&self, key: i64, chat: i64, user: i64) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT query FROM sessions WHERE key=$1 AND kind=0 AND chat=$2 AND owner_id=$3 AND expires>now()")
            .bind(key).bind(chat).bind(user).fetch_optional(&self.pool).await?)
    }
    pub async fn snapshot(
        &self,
        key: i64,
        kind: usize,
        page: usize,
        chat: i64,
        user: i64,
        q: &str,
    ) -> Result<Option<Vec<Hit>>> {
        let start = page * PAGE;
        let existing:Option<Vec<i64>>=sqlx::query_scalar("SELECT ids FROM sessions WHERE key=$1 AND kind=$2 AND chat=$3 AND owner_id=$4 AND query=$5 AND expires>now()")
            .bind(key).bind(kind as i32).bind(chat).bind(user).bind(q).fetch_optional(&self.pool).await?;
        let fresh = existing.is_none();
        let mut ids = existing.unwrap_or_default();
        if start > ids.len() {
            return Ok(None);
        }
        if fresh || start + PAGE >= ids.len() {
            let mut pos = ids.len().saturating_sub(25);
            let mut seen: std::collections::HashSet<_> = ids.iter().copied().collect();
            while pos <= 50000 {
                let mut chunk = self.window(q, kind, pos, 100).await?;
                let has_more = chunk.len() == 100;
                if fresh && key >= 0 && !q.is_empty() && pos == 0 {
                    self.enrich_results(q, kind, &mut chunk).await?;
                    // Keep extra matches inside the overlap used for the next window.
                    chunk.truncate(125);
                }
                ids.extend(chunk.iter().map(|h| h.id).filter(|id| seen.insert(*id)));
                if ids.len() > start + PAGE || !has_more {
                    break;
                }
                pos += 100;
            }
            sqlx::query("INSERT INTO sessions(key,kind,owner_id,chat,query,ids) VALUES($1,$2,$3,$4,$5,$6)
                ON CONFLICT(key,kind) DO UPDATE SET ids=excluded.ids,query=excluded.query,expires=excluded.expires,
                chat=excluded.chat,owner_id=excluded.owner_id")
                .bind(key).bind(kind as i32).bind(user).bind(chat).bind(q).bind(&ids).execute(&self.pool).await?;
        }
        self.by_ids(&ids[start..(start + PAGE + 1).min(ids.len())], kind)
            .await
            .map(Some)
    }
}
