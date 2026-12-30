use anyhow::{Result, ensure};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tiny_http::{Header, Method, Response, Server};

#[derive(Default)]
pub struct Metrics {
    searches: AtomicU64,
    failures: AtomicU64,
    micros: AtomicU64,
    buckets: [AtomicU64; 6],
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub redis_errors: AtomicU64,
    pub limited: AtomicU64,
    pub meili_errors: AtomicU64,
    pub sync_errors: AtomicU64,
    pub dead: AtomicU64,
    pub backlog: AtomicU64,
}
const BOUNDS: [u64; 6] = [5, 10, 50, 100, 500, 1000];

impl Metrics {
    pub fn observe(&self, elapsed: Duration, failed: bool) {
        self.searches.fetch_add(1, Relaxed);
        self.failures.fetch_add(failed as u64, Relaxed);
        let us = elapsed.as_micros() as u64;
        self.micros.fetch_add(us, Relaxed);
        for (bound, bucket) in BOUNDS.iter().zip(&self.buckets) {
            if us <= bound * 1000 {
                bucket.fetch_add(1, Relaxed);
            }
        }
    }
    pub fn summary(&self) -> String {
        let n = self.searches.load(Relaxed);
        let hits = self.cache_hits.load(Relaxed);
        let misses = self.cache_misses.load(Relaxed);
        format!(
            "📊 本次运行\n搜索 {n} 次，平均 {:.2} ms\n失败 {} 次（{:.2}%）\n缓存命中 {hits}/{}\n限流 {} 次\nRedis 错误 {} 次\n搜索引擎错误 {} 次\n索引同步错误 {} 次",
            self.micros.load(Relaxed) as f64 / n.max(1) as f64 / 1000.,
            self.failures.load(Relaxed),
            100. * self.failures.load(Relaxed) as f64 / n.max(1) as f64,
            hits + misses,
            self.limited.load(Relaxed),
            self.redis_errors.load(Relaxed),
            self.meili_errors.load(Relaxed),
            self.sync_errors.load(Relaxed)
        )
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (name, count) in [
            ("searches", &self.searches),
            ("search_failures", &self.failures),
            ("cache_hits", &self.cache_hits),
            ("cache_misses", &self.cache_misses),
            ("rate_limited", &self.limited),
            ("redis_errors", &self.redis_errors),
            ("meili_errors", &self.meili_errors),
            ("sync_errors", &self.sync_errors),
        ] {
            out.push_str(&format!(
                "# TYPE tg_{name}_total counter\ntg_{name}_total {}\n",
                count.load(Relaxed)
            ));
        }
        let n = self.searches.load(Relaxed);
        out.push_str(&format!("# TYPE tg_dead_letters gauge\ntg_dead_letters {}\n# TYPE tg_inbox_pending gauge\ntg_inbox_pending {}\n",self.dead.load(Relaxed),self.backlog.load(Relaxed)));
        out.push_str("# TYPE tg_search_seconds histogram\n");
        for (bound, bucket) in BOUNDS.iter().zip(&self.buckets) {
            out.push_str(&format!(
                "tg_search_seconds_bucket{{le=\"{}\"}} {}\n",
                *bound as f64 / 1000.,
                bucket.load(Relaxed)
            ));
        }
        out.push_str(&format!("tg_search_seconds_bucket{{le=\"+Inf\"}} {n}\ntg_search_seconds_sum {}\ntg_search_seconds_count {n}\n",self.micros.load(Relaxed) as f64/1e6));
        out
    }

    pub fn listen(self: &Arc<Self>, addr: SocketAddr) -> Result<SocketAddr> {
        ensure!(addr.ip().is_loopback(), "METRICS_ADDR 仅支持本地回环地址");
        let server = Server::http(addr).map_err(|e| anyhow::anyhow!("{e}"))?;
        let local = server.server_addr().to_ip().unwrap();
        let metrics = self.clone();
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let reply = if req.method() == &Method::Get && req.url() == "/metrics" {
                    Response::from_string(metrics.render()).with_header(
                        Header::from_bytes(
                            "Content-Type",
                            "text/plain; version=0.0.4; charset=utf-8",
                        )
                        .unwrap(),
                    )
                } else {
                    Response::from_string("Not found").with_status_code(404)
                };
                let _ = req.respond(reply);
            }
        });
        Ok(local)
    }
}

#[tokio::test]
async fn prometheus_endpoint() -> Result<()> {
    let metrics = Arc::new(Metrics::default());
    metrics.observe(Duration::from_millis(7), true);
    let addr = metrics.listen("127.0.0.1:0".parse()?)?;
    let text = reqwest::get(format!("http://{addr}/metrics"))
        .await?
        .text()
        .await?;
    assert!(text.contains("tg_search_failures_total 1\n"));
    assert!(text.contains("tg_search_seconds_bucket{le=\"0.01\"} 1\n"));
    assert!(metrics.listen("0.0.0.0:0".parse()?).is_err());
    Ok(())
}
