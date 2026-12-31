#!/usr/bin/env bash
# Ubuntu 24.04 LTS, fresh VPS. Run with sudo bash deploy-tg-search.sh
set -Eeuo pipefail
set +x
umask 077
repo=https://github.com/1004cq/tg-search.git
# Keep the app, Dockerfile and Compose definitions at the same tested revision.
revision=c43ed4d28e51e1b8f3867ba0e7410dffc564a3a5
dest=/opt/tg-search
fail() { echo "$*" >&2; exit 1; }
install_tools() {
  [[ $EUID == 0 ]] || fail '请使用 sudo bash deploy-tg-search.sh'
  source /etc/os-release
  [[ $ID == ubuntu && $VERSION_ID == 24.04 ]] || fail '此脚本适用于 Ubuntu 24.04 LTS。'
  apt-get update
  apt-get install -y git openssl curl jq ca-certificates
  if ! command -v docker >/dev/null; then
    apt-get install -y docker.io docker-compose-v2 docker-buildx
    systemctl enable --now docker
  fi
  docker compose version || fail '请先安装 Docker Compose v2.24.4 或更新版。'
  docker info >/dev/null || fail 'Docker 未运行，请检查 systemctl status docker 和 VPS 的容器支持。'
}
checkout() {
  if [[ ! -e "$dest" ]]; then
    [[ -z $(docker volume ls -q --filter label=com.docker.compose.project=tgsearchvps) ]] ||
      fail '已有数据卷。请先找回原 .env，避免重置密码。'
    install -d -m 700 "$dest"
    git -C "$dest" init -q
    git -C "$dest" remote add origin "$repo"
    git -C "$dest" fetch --depth 1 origin "$revision"
    git -C "$dest" checkout -q -b main FETCH_HEAD
    touch "$dest/.git/tg-bootstrap-v1"
  fi
  cd "$dest"
  [[ -f .git/tg-bootstrap-v1 && $(git rev-parse HEAD) == "$revision" ]] ||
    fail '已有其他安装或下载不完整，停止以保护原项目。'
  chmod 644 search-settings.json ops/backup.sh
}
configure() {
  if [[ ! -e .env ]]; then
    [[ -z $(docker volume ls -q --filter label=com.docker.compose.project=tgsearchvps) ]] ||
      fail '发现已有数据卷，不能重新生成 .env，请从备份恢复。'
    local pg redis master
    pg=$(openssl rand -hex 24)
    redis=$(openssl rand -hex 24)
    master=$(openssl rand -hex 32)
    cat >.env.new <<ENV
COMPOSE_PROJECT_NAME=tgsearchvps
COMPOSE_PROFILES=search,cache,app,backup
POSTGRES_PASSWORD=$pg
REDIS_PASSWORD=$redis
MEILI_MASTER_KEY=$master
BOT_MEILI_URL=http://meili:7700
BOT_REDIS_URL=redis://:$redis@redis:6379/0
BOT_WORKERS=2
DB_POOL_SIZE=6
ADMIN_IDS=
CHANNEL_IDS=
ENV
    mv .env.new .env
  fi
  chmod 600 .env
  if [[ ! -e compose.override.yaml ]]; then
    cat >compose.override.yaml <<'YAML'
x-local: &local
  restart: unless-stopped
  logging:
    driver: local
    options:
      max-size: "10m"
      max-file: "3"
services:
  db:
    <<: *local
    ports: !reset []
  meili:
    <<: *local
    ports: !reset []
    environment:
      MEILI_MAX_INDEXING_MEMORY: 512MiB
      MEILI_MAX_INDEXING_THREADS: "1"
  redis:
    <<: *local
    ports: !reset []
  bot:
    <<: *local
    ports: !reset []
    build:
      dockerfile: Dockerfile.vps
  backup: *local
YAML
    printf '%s\n' 'compose.override.yaml' 'Dockerfile.vps' >>.git/info/exclude
  fi
  # Limit parallelism when compiling on a small VPS. Make the binary executable by the app user.
  sed -e 's/cargo build --locked --release/cargo build --locked --release -j 2/' \
      -e 's/COPY --from=build /COPY --from=build --chmod=0755 /' Dockerfile > Dockerfile.vps
  docker compose config --format json | jq -e '
    (.services | has("bot") and has("db") and has("meili") and has("redis") and has("backup"))
    and all(.services[]; (.ports // []) | length == 0)
  ' >/dev/null || fail 'Compose 配置不完整或仍然映射端口，请检查版本和 compose.override.yaml。'
}
create_key() {
  local actions=$1
  printf '{"actions":%s,"indexes":["tg_resources"],"expiresAt":null}' "$actions" |
    docker compose exec -T meili sh -ec 'curl -fsS -X POST http://127.0.0.1:7700/keys -H "Authorization: Bearer $MEILI_MASTER_KEY" -H "Content-Type: application/json" --data-binary @-' |
    jq -er '.key | select(type=="string" and length>0)'
}
bootstrap_services() {
  docker compose up -d --wait --wait-timeout 150 db meili redis
  if ! grep -q '^MEILI_WRITE_KEY=.' .env; then
    local write search
    write=$(create_key '["indexes.get","indexes.create","documents.add","documents.delete","settings.update","tasks.get"]')
    search=$(create_key '["search"]')
    cp .env .env.new
    printf 'MEILI_WRITE_KEY=%s\nMEILI_SEARCH_KEY=%s\n' "$write" "$search" >>.env.new
    mv .env.new .env
  fi
  docker compose run --rm --no-deps bot migrate
  docker compose run --rm --no-deps bot sync
  docker compose run --rm --no-deps bot stats
  docker compose up -d backup
}
telegram() {
  printf 'url = "https://api.telegram.org/bot%s/%s"\n' "$token" "$1" |
    curl -qfsS --max-time 20 --config -
}
launch_bot() {
  local token name admin
  token=$(sed -n 's/^BOT_TOKEN=//p' .env)
  if [[ -z $token ]]; then
    read -rsp '粘贴 BotFather 的 Token（输入隐藏），再按回车：' token
    echo
    [[ $token =~ ^[0-9]+:[A-Za-z0-9_-]+$ ]] || fail 'Token 格式无效，请重新运行。'
    name=$(telegram getMe | jq -er 'select(.ok).result.username') ||
      fail 'Telegram 验证失败，请检查网络和 Token 后重新运行。'
    telegram getWebhookInfo | jq -e '.ok and .result.url==""' >/dev/null ||
      fail '检测到 Webhook 或请求失败。请检查旧部署，脚本不会自动删除 Webhook。'
    printf 'BOT_TOKEN=%s\n' "$token" >> .env
    echo "已验证 @$name"
  fi
  docker compose up -d --no-build bot
  for attempt in {1..35}; do
    if docker compose logs --tail=25 bot 2>&1 | grep '已启动，已收录'; then
      if grep -qx 'ADMIN_IDS=' .env; then
        read -rp '请私聊机器人发送 /id，在此输入你自己的数字 ID（回车跳过）：' admin
        if [[ -n $admin ]]; then
          [[ $admin =~ ^[1-9][0-9]{0,18}$ ]] || fail '管理员 ID 必须是正整数。'
          sed -i "s/^ADMIN_IDS=$/ADMIN_IDS=$admin/" .env
          docker compose up -d --no-build bot
        fi
      fi
      docker compose ps
      echo '请在 Telegram 私聊机器人测试 /start。管理目录为 /opt/tg-search。'
      return
    fi
    sleep 2
  done
  fail '尚未确认启动。请在 /opt/tg-search 执行 docker compose logs --tail 40 bot'
}
main() {
  install_tools
  checkout
  configure
  docker compose build bot
  bootstrap_services
  launch_bot
}
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then main; fi
