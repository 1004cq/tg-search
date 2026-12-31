#!/usr/bin/env bash
# Standard Ubuntu deployment, separate session and archive outside the repository.
set -euo pipefail
set +x
umask 077
cd /opt/tg-search
[[ $EUID == 0 ]] || { echo '请使用 sudo bash ops/collector/userbot.sh'; exit 1; }
state=/var/lib/tg-search-userbot
unit=tg-search-userbot.service
runner=("$state/venv/bin/python" -Bu ops/collector/userbot.py)

install_runtime() {
    install -d -m 700 "$state"
    if ! dpkg-query -W -f='${Status}' python3-venv 2>/dev/null | grep -q 'install ok installed'; then
        apt-get update
        apt-get install -y python3-venv
    fi
    /usr/bin/python3 -m venv "$state/venv"
    "$state/venv/bin/python" -m pip install --no-cache-dir -r ops/collector/requirements-userbot.txt
}

case "${1:-}" in
    setup|login|all|enable)
        for service in db bot; do
            docker compose ps --services --status running | grep -qx "$service" || {
                echo "请先启动 $service 容器"; exit 1;
            }
        done
        if [[ $1 != enable ]]; then
            if systemctl is-active --quiet "$unit"; then
                echo "采集正在运行。如需重新登录或切换范围，请先执行 sudo systemctl stop $unit"
                exit 1
            fi
            if [[ $1 == setup || ! -x ${runner[0]} ]]; then
                install_runtime
            fi
            if [[ $1 == all ]]; then
                "${runner[@]}" all
            else
                "${runner[@]}" login
            fi
        fi
        [[ -s $state/owner.json && -s $state/account.session ]] || {
            echo '请先执行 bash ops/collector/userbot.sh setup'; exit 1;
        }
        install -m 644 "ops/collector/$unit" /etc/systemd/system/
        systemctl daemon-reload
        systemctl enable "$unit"
        systemctl restart "$unit"
        systemctl status "$unit" --no-pager
        ;;
    list|once)
        "${runner[@]}" "$1"
        ;;
    *)
        echo '用法 bash ops/collector/userbot.sh setup|login|all|list|once|enable'
        exit 1
        ;;
esac
