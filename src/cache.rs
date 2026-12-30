use crate::metrics::Metrics;
use anyhow::{Context, Result, ensure};
use redis::{Commands, Connection, RedisResult};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

#[derive(Default)]
struct Window {
    minute: u64,
    counts: HashMap<i64, u32>,
}

struct Link {
    conn: Option<Connection>,
    retry: Instant,
}

pub struct Cache {
    client: Option<redis::Client>,
    link: Mutex<Link>,
    local: Mutex<Window>,
    limit: u32,
    ttl: u64,
    pub metrics: Arc<Metrics>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            client: None,
            link: Mutex::new(Link {
                conn: None,
                retry: Instant::now(),
            }),
            local: Mutex::default(),
            limit: 30,
            ttl: 60,
            metrics: Arc::default(),
        }
    }
}

impl Cache {
    pub fn from_env() -> Result<Self> {
        let url = env::var("REDIS_URL").unwrap_or_default();
        let limit = env::var("SEARCHES_PER_MINUTE")
            .unwrap_or_else(|_| "30".into())
            .parse()
            .context("SEARCHES_PER_MINUTE 无效")?;
        let ttl = env::var("CACHE_TTL_SECONDS")
            .unwrap_or_else(|_| "60".into())
            .parse()
            .context("CACHE_TTL_SECONDS 无效")?;
        Self::new(&url, limit, ttl)
    }

    pub fn new(url: &str, limit: u32, ttl: u64) -> Result<Self> {
        ensure!(limit > 0 && ttl <= 3600, "限额须为正数，缓存秒数为 0–3600");
        let client = if url.is_empty() {
            None
        } else {
            Some(redis::Client::open(url).map_err(|_| anyhow::anyhow!("REDIS_URL 无效"))?)
        };
        Ok(Self {
            client,
            limit,
            ttl,
            ..Default::default()
        })
    }

    // Bound blocking time and avoid retrying a failed connection on every update.
    fn run<T>(&self, op: impl FnOnce(&mut Connection) -> RedisResult<T>) -> Option<T> {
        let client = self.client.as_ref()?;
        let mut link = self.link.lock().ok()?;
        if Instant::now() < link.retry {
            return None;
        }
        let timeout = Duration::from_millis(200);
        let result = (|| {
            if link.conn.is_none() {
                let conn = client.get_connection_with_timeout(timeout)?;
                conn.set_read_timeout(Some(timeout))?;
                conn.set_write_timeout(Some(timeout))?;
                link.conn = Some(conn);
            }
            op(link.conn.as_mut().unwrap())
        })();
        match result {
            Ok(value) => Some(value),
            Err(_) => {
                link.conn = None;
                link.retry = Instant::now() + Duration::from_secs(3);
                self.metrics.redis_errors.fetch_add(1, Relaxed);
                eprintln!("Redis 请求失败，暂时使用本地限流并跳过缓存");
                None
            }
        }
    }

    pub fn enabled(&self) -> bool {
        self.client.is_some() && self.ttl > 0
    }

    pub fn get(&self, key: &str) -> Option<Vec<i64>> {
        let body = self.run(|c| c.get::<_, Option<String>>(key))?;
        body.and_then(|s| serde_json::from_str::<Vec<i64>>(&s).ok())
            .filter(|ids| ids.len() <= crate::catalog::PAGE + 1)
    }

    pub fn set(&self, key: &str, ids: &[i64]) {
        if let Ok(value) = serde_json::to_string(ids) {
            self.run(|c| c.set_ex::<_, _, ()>(key, value, self.ttl));
        }
    }

    pub fn allow(&self, user: i64) -> bool {
        let minute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / 60;
        let local = {
            let mut w = self.local.lock().unwrap();
            if w.minute != minute {
                w.minute = minute;
                w.counts.clear();
            }
            let count = w.counts.entry(user).or_default();
            *count = count.saturating_add(1);
            *count <= self.limit
        };
        let allowed = local
            && self
                .run(|c| {
                    let script = redis::Script::new(
                        "local n = redis.call('INCR',KEYS[1])
                 if n == 1 then redis.call('EXPIRE',KEYS[1],120) end
                 return n",
                    );
                    let key = format!("tg:limit:{minute}:{}", digest(&user.to_string()));
                    script.key(key).invoke::<u64>(c)
                })
                .is_none_or(|n| n <= u64::from(self.limit));
        if !allowed {
            self.metrics.limited.fetch_add(1, Relaxed);
        }
        allowed
    }
}
