use crate::catalog::{Catalog, Hit, PAGE};
use anyhow::Result;
impl Catalog {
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
                let chunk = self.window(q, kind, pos, 100).await?;
                ids.extend(chunk.iter().map(|h| h.id).filter(|id| seen.insert(*id)));
                if ids.len() > start + PAGE || chunk.len() < 100 {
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
