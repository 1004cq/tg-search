#!/usr/bin/env bash
# For the standard /opt/tg-search deployment. Run as root after reviewing config.json.
set -euo pipefail
umask 077
cd /opt/tg-search
[[ $EUID == 0 ]] || { echo '请用 sudo bash ops/collector/enable.sh'; exit 1; }
[[ -f compose.yaml && -f ops/collector/config.json ]] || {
    echo '请先配置 /opt/tg-search/ops/collector/config.json'; exit 1;
}
for service in db bot; do
    docker compose ps --services --status running | grep -qx "$service" || {
        echo "请先启动 $service 容器"; exit 1;
    }
done
/usr/bin/python3 -B -c 'from ops.collector import collect; collect.load_config(collect.ROOT / "config.json")'
install -m 644 ops/collector/tg-search-collector.{service,timer} /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now tg-search-collector.timer
systemctl start tg-search-collector.service
systemctl list-timers tg-search-collector.timer
