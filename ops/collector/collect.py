#!/usr/bin/env python3
"""Read public Telegram previews. Preview by default, import only with --apply."""
import argparse
import fcntl
import hashlib
import heapq
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from html.parser import HTMLParser
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request, build_opener

NAME = r"[A-Za-z][A-Za-z0-9_]{3,31}"
LINK = re.compile(r"(?<![\w./@-])(?:https?://)?t\.me/(?:s/)?(" + NAME +
                  r")(?=[/?#\s]|[^\x00-\x7f]|[),;!<>'\"]|\.(?!\w)|$)", re.I | re.ASCII)
MENTION = re.compile(r"(?<![\w@./+-])@(" + NAME + r")(?!\w)", re.ASCII)
RESERVED = set("joinchat addstickers addemoji addlist share proxy socks login "
               "setlanguage confirmphone invoice boost contact giftcode instantview "
               "resolve web apps download addtheme privatepost".split())
MAX_BYTES = 3 * 1024 * 1024
ROOT = Path(__file__).resolve().parent
RULES = json.loads((ROOT.parents[1] / "src/gambling.json").read_text(encoding="utf8"))
FOLD = str.maketrans(RULES["traditional"], RULES["simplified"])
FOLD.update({i: i - 0xfee0 for i in range(0xff01, 0xff5f)})
NON_WORD = re.compile("[^a-z0-9㐀-鿿]+")


def gambling(*fields):
    # Same field boundaries, normalization and precedence as src/gambling.rs.
    text = "|".join(NON_WORD.sub("", (value or "").translate(FOLD).lower()) for value in fields)

    def has(key):
        return any(word in text for word in RULES[key])

    return ((has("direct") or (has("context") and has("promotion")))
            and (not has("public_interest") or has("call_to_action")))


def names(text):
    for pattern in (LINK, MENTION):
        for match in pattern.finditer(text):
            name = match[1].lower()
            if name not in RESERVED:
                yield name


def username(raw):
    raw = raw.strip().lower().rstrip("/")
    raw = re.sub(r"^(?:@|(?:https://)?t\.me/(?:s/)?)", "", raw)
    if not re.fullmatch(NAME, raw) or raw in RESERVED:
        raise ValueError(f"无效的公开频道名 {raw!r}")
    return raw


def clean(text):
    return " ".join(text.replace("\0", "").split())


class Preview(HTMLParser):
    """Only read the channel header and the body of matching data-post entries."""
    def __init__(self, name):
        super().__init__()
        self.name = name
        self.title = self.about = ""
        self.depth = 0
        self.post = self.field = None
        self.duration = False
        self.posts = {}
        self.links = set()
        self.filtered = set()
        self.excluded = False
        self.before = None

    def handle_starttag(self, tag, attrs):
        a = {k: v or "" for k, v in attrs}
        classes = set(a.get("class", "").split())
        if tag == "meta":
            if a.get("property") == "og:title":
                self.title = clean(a.get("content", ""))
            elif a.get("property") == "og:description":
                self.about = clean(a.get("content", ""))
        if tag == "link" and a.get("rel") == "prev":
            m = re.fullmatch(r"(?:https://t\.me)?/s/" + self.name + r"\?before=([1-9]\d{0,9})",
                             a.get("href", "").lower())
            if m:
                self.before = int(m[1])
        if tag == "div":
            self.depth += 1
            if "tgme_widget_message" in classes:
                m = re.fullmatch(self.name + r"/([1-9][0-9]{0,9})", a.get("data-post", "").lower())
                if m and int(m[1]) <= 4294967295:
                    self.post = self.depth, int(m[1])
                    self.posts[self.post[1]] = {"kind": "其他", "text": [], "urls": []}
            if self.post and "tgme_widget_message_text" in classes:
                self.field = self.depth
        if not self.post:
            return
        row = self.posts[self.post[1]]
        if tag == "time" and "message_video_duration" in classes:
            self.duration = True
        for marker, kind in (("video_player", "视频"), ("voice_player", "音乐"),
                             ("audio_player", "音乐"), ("document_wrap", "文件"),
                             ("photo_wrap", "图片")):
            if "tgme_widget_message_" + marker in classes and row["kind"] == "其他":
                row["kind"] = kind
        if self.field and tag == "br":
            row["text"].append("\n")
        if tag == "a" and (self.field or "tgme_widget_message_inline_button" in classes):
            row["urls"].append(a.get("href", ""))

    def handle_data(self, data):
        if self.duration and self.post and re.fullmatch(r"[0-9]{1,5}(?::[0-5][0-9]){1,2}", data.strip()):
            self.posts[self.post[1]]["duration"] = data.strip()
        if self.field and self.post:
            self.posts[self.post[1]]["text"].append(data)

    def handle_endtag(self, tag):
        if tag == "time":
            self.duration = False
        if tag == "div":
            if self.depth == self.field:
                self.field = None
            if self.post and self.depth == self.post[0]:
                self.post = None
            self.depth = max(0, self.depth - 1)

    def resources(self):
        if not self.title or not self.posts:
            return []
        base = "https://t.me/" + self.name
        if gambling(self.name, self.title, self.about):
            self.excluded = True
            self.filtered.add(base)
            self.filtered.update(f"{base}/{mid}" for mid in self.posts)
            return []
        rows = [dict(url=base, kind="频道", title=self.title[:100], description=self.about[:1000])]
        self.links.update(names(self.title))
        self.links.update(names(self.about))
        for mid, post in self.posts.items():
            body = "".join(post["text"]).strip()
            if gambling(self.name, self.title, body, *post["urls"]):
                self.filtered.add(f"{base}/{mid}")
                continue
            for url in post["urls"]:
                self.links.update(names(url))
            self.links.update(names(body))
            if not clean(body) and post["kind"] == "其他":
                continue
            title = clean(body.split("\n", 1)[0]) or post["kind"]
            if post["kind"] == "视频" and post.get("duration"):
                title = f"[{post['duration']}] {title}"
            rows.append(dict(url=f"{base}/{mid}", kind=post["kind"], title=title[:90],
                             description=clean(f"{self.title} · {body}")[:950]))
        return rows


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def fetch(name, before):
    url = "https://t.me/s/" + username(name)
    if before:
        url += f"?before={int(before)}"
    req = Request(url, headers={"User-Agent": "tg-search-preview/1.0", "Accept": "text/html"})
    with build_opener(NoRedirect).open(req, timeout=15) as res:
        if res.status != 200 or res.headers.get_content_type() != "text/html":
            raise ValueError("非预览页")
        raw = res.read(MAX_BYTES + 1)
        if len(raw) > MAX_BYTES:
            raise ValueError("页面超过 3 MiB")
        return raw.decode("utf-8")


def load_config(path):
    config = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(config, dict):
        raise ValueError("配置必须是 JSON 对象")
    limits = {"depth": (1, 0, 3), "max_channels": (40, 1, 500),
              "requests": (12, 1, 100), "pages": (2, 1, 5), "delay": (5, 3, 60)}
    extra = config.keys() - (limits.keys() | {"seeds", "exclude", "directories", "forwarded_seeds"})
    if extra:
        raise ValueError(f"未知配置项 {extra}")
    if not isinstance(config.setdefault("forwarded_seeds", False), bool):
        raise ValueError("forwarded_seeds 需要 true 或 false")
    for key, (default, low, high) in limits.items():
        value = config.setdefault(key, default)
        if type(value) is not int or not low <= value <= high:
            raise ValueError(f"{key} 需要 {low} 到 {high} 的整数")
    for key in ("seeds", "exclude", "directories"):
        values = config.setdefault(key, [])
        if not isinstance(values, list) or not all(isinstance(v, str) for v in values):
            raise ValueError(f"{key} 需要字符串数组")
    seeds = {username(v) for v in config["seeds"]}
    for filename in config["directories"]:
        # Only local, operator-provided HTML snapshots. Never follow directory URLs.
        with (path.parent / filename).open("rb") as f:
            data = f.read(MAX_BYTES + 1)
        if len(data) > MAX_BYTES:
            raise ValueError("导航页文件超过 3 MiB")
        seeds.update(names(data.decode("utf-8")))
    config["exclude"] = {username(v) for v in config["exclude"]}
    config["seeds"] = seeds - config["exclude"]
    if len(config["seeds"]) > config["max_channels"] or (not config["seeds"] and not config["forwarded_seeds"]):
        raise ValueError("请配置有效种子，数量不能超过 max_channels")
    return config


def crawl(cfg, state, get=fetch, sleep=time.sleep, filtered=None):
    now = time.time()
    if now < state.get("retry_after", 0):
        print("限流冷却中，跳过本轮", file=sys.stderr)
        return {}, 0
    old = state.get("channels", {})
    cooldown = {key: until for key, until in state.get("unavailable", {}).items() if until > now}
    state["unavailable"] = cooldown
    channels = {}
    queue = []

    def add(name, parent, level):
        if gambling(name) or (parent and name in cooldown):
            return
        if name in channels or name in cfg["exclude"] or len(channels) >= cfg["max_channels"]:
            return
        previous = old.get(name, {})
        last = previous.get("last", 0)
        retry = previous.get("retry", 0)
        channels[name] = dict(parent=parent, level=level, last=last, retry=retry)
        if retry <= now:
            heapq.heappush(queue, (last, level, name))

    for name in sorted(cfg["seeds"]):
        add(name, None, 0)
    # Rebuild only branches still reachable from enabled seeds.
    for level in range(1, cfg["depth"] + 1):
        for name, entry in old.items():
            parent = entry["parent"]
            if parent in channels and channels[parent]["level"] == level - 1:
                add(username(name), parent, level)
    state["channels"] = channels
    rows = {}
    attempts = failures = 0
    while queue and attempts < cfg["requests"]:
        _, level, name = heapq.heappop(queue)
        before = None
        channels[name].update(last=time.time(), retry=0)
        for _ in range(min(cfg["pages"], cfg["requests"] - attempts)):
            if attempts:
                sleep(cfg["delay"])
            attempts += 1
            try:
                page = Preview(name)
                page.feed(get(name, before))
                page.close()
                items = page.resources()
                if filtered is not None:
                    filtered.update(page.filtered)
                if page.excluded:
                    channels[name]["retry"] = time.time() + 86400
                    break
                if not items:
                    raise ValueError("未找到可验证的公开帖子")
            except (OSError, HTTPException, ValueError) as e:
                failures += 1
                print(f"@{name} 获取失败 {e}", file=sys.stderr)
                if isinstance(e, HTTPError) and e.code == 429:
                    wait = e.headers.get("Retry-After", "")
                    state["retry_after"] = time.time() + max(900, int(wait) if wait.isdecimal() else 0)
                    return rows, failures
                if not before:
                    if level and (isinstance(e, ValueError) or
                                  isinstance(e, HTTPError) and e.code in (301, 302, 403, 404)):
                        # A mention may point to a user or bot. Free its queue slot.
                        del channels[name]
                        cooldown[name] = time.time() + 86400
                    else:
                        channels[name]["retry"] = time.time() + 3600
                break
            for row in items:
                rows.setdefault(row["url"], row)
            if level < cfg["depth"]:
                for other in sorted(page.links):
                    add(other, name, level + 1)
            if not page.before or page.before > min(page.posts) or (before and page.before >= before):
                break
            before = page.before
    return rows, failures


def digest(row):
    data = json.dumps(row, sort_keys=True, ensure_ascii=False)
    return hashlib.sha256(data.encode()).hexdigest()


def compose(project, args, data):
    return subprocess.run(["docker", "compose", "exec", "-T", *args], cwd=project,
                          input=data, capture_output=True, encoding="utf-8", check=True,
                          timeout=120).stdout


def add_forwarded(project, cfg):
    """Prefer explicit seeds. Only accept active channels published by a forward."""
    if len(cfg["seeds"]) >= cfg["max_channels"]:
        return
    query = """
    BEGIN READ ONLY;
    SELECT DISTINCT ON (r.id) split_part(r.url, '/', 4)
    FROM resources r JOIN audit a ON a.target=r.url AND a.action='/forward'
    WHERE r.kind='频道' AND r.active AND NOT r.blocked
        AND r.url ~ '^https://t[.]me/[a-z][a-z0-9_]{3,31}$'
        AND NOT EXISTS (SELECT FROM sources s WHERE s.username=split_part(r.url,'/',4))
        AND NOT EXISTS (SELECT FROM audit d WHERE d.action='/del' AND d.target=r.url)
    ORDER BY r.id DESC LIMIT 500;
    COMMIT;
    """
    output = compose(project, ["db", "psql", "-XqAt", "-v", "ON_ERROR_STOP=1",
                               "-U", "tg_search", "-d", "tg_search"], query)
    for name in output.splitlines():
        if name not in cfg["exclude"]:
            cfg["seeds"].add(username(name))
        if len(cfg["seeds"]) >= cfg["max_channels"]:
            break


def inspect_rows(project, urls):
    # The only SQL interpolation is a hex-encoded JSON array of canonical URLs.
    payload = json.dumps(urls).encode().hex()
    query = f"""
    BEGIN READ ONLY;
    WITH requested AS (
        SELECT jsonb_array_elements_text(convert_from(decode('{payload}','hex'),'UTF8')::jsonb) AS url
    ), links AS (
        SELECT url, split_part(url,'/',4) AS name FROM requested
    )
    SELECT json_build_object('url', l.url,
        'protected', r.chat_id IS NOT NULL OR r.blocked IS TRUE OR r.active IS FALSE
            OR EXISTS (SELECT 1 FROM sources s WHERE s.username=l.name)
            OR l.url IN (SELECT target FROM audit WHERE action='/del')
            OR ('https://t.me/' || l.name) IN (SELECT target FROM audit WHERE action='/del')
            OR EXISTS (SELECT 1 FROM resources b WHERE b.url='https://t.me/' || l.name
                       AND (b.blocked OR NOT b.active)),
        'current', CASE WHEN r.id IS NOT NULL THEN json_build_object(
             'url',r.url,'title',r.title,'description',r.description,'kind',r.kind) END)
    FROM links l LEFT JOIN resources r ON r.url=l.url;
    COMMIT;
    """
    out = compose(project, ["db", "psql", "-XqAt", "-v", "ON_ERROR_STOP=1",
                            "-U", "tg_search", "-d", "tg_search"], query)
    entries = [json.loads(line) for line in out.splitlines()]
    if {entry["url"] for entry in entries} != set(urls):
        raise ValueError("数据库检查不完整，已取消导入")
    return entries


def import_rows(project, rows):
    # Use the deployed Rust CLI, including its transaction, validation and outbox.
    command = """umask 077
file=$(mktemp)
trap 'rm -f "$file"' EXIT
cat > "$file"
tg-search import "$file"
"""
    compose(project, ["bot", "sh", "-ec", command], json.dumps(rows, ensure_ascii=False))


def hide_edits(project, urls, known):
    # Only hide our own unchanged previous version. Repeat the content comparison
    # in the UPDATE so that a concurrent manual correction wins.
    candidates = [url for url in urls if known.get(url)]
    for start in range(0, len(candidates), 500):
        entries = inspect_rows(project, candidates[start:start+500])
        old = [e["current"] for e in entries if not e["protected"] and e["current"]
               and digest(e["current"]) == known[e["url"]]]
        if not old:
            continue
        payload = json.dumps(old).encode().hex()
        query = f"""
        UPDATE resources r SET active=false
        FROM jsonb_to_recordset(convert_from(decode('{payload}','hex'),'UTF8')::jsonb)
            AS v(url text, kind text, title text, description text)
        WHERE r.url=v.url AND r.active AND NOT r.blocked AND r.chat_id IS NULL
            AND (r.kind,r.title,r.description)=(v.kind,v.title,v.description)
            AND NOT EXISTS(SELECT FROM sources WHERE username=split_part(r.url,'/',4));
        """
        compose(project, ["db", "psql", "-XqAt", "-v", "ON_ERROR_STOP=1",
                          "-U", "tg_search", "-d", "tg_search"], query)


def apply(project, rows, state, filtered=()):
    known = state.setdefault("hashes", {})
    hide_edits(project, filtered, known)
    pending = []
    skipped = 0
    candidates = [url for url, row in rows.items() if known.get(url) != digest(row)]
    for start in range(0, len(candidates), 500):
        for entry in inspect_rows(project, candidates[start:start+500]):
            url, current = entry["url"], entry["current"]
            if entry["protected"] or (current and digest(current) != known.get(url)):
                skipped += 1
                continue
            pending.append(rows[url])
    if pending:
        import_rows(project, pending)
        known.update({row["url"]: digest(row) for row in pending})
    # Keep the current preview window per channel, not an all-time archive.
    refreshed = {url for url in rows if url.count("/") == 3}
    state["hashes"] = {url: signature for url, signature in known.items()
                       if url in rows or url.rsplit("/", 1)[0] not in refreshed}
    print(f"已导入 {len(pending)} 条，跳过受保护记录 {skipped} 条", file=sys.stderr)


def save(path, value):
    # Keep the previous checkpoint if the import or the write is interrupted.
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=path.parent, delete=False) as f:
        try:
            json.dump(value, f, ensure_ascii=False, indent=2)
            f.write("\n")
            f.flush()
            os.replace(f.name, path)
        finally:
            Path(f.name).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=ROOT / "config.json")
    parser.add_argument("--project", type=Path, default=ROOT.parent.parent)
    parser.add_argument("--apply", action="store_true", help="导入并保存发现队列，默认仅预览")
    args = parser.parse_args()
    cfg = load_config(args.config)
    base = args.config.resolve().parent
    path = base / "state.json"
    with (base / "collect.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        state = json.loads(path.read_text()) if path.exists() else {}
        if (args.apply or cfg["forwarded_seeds"]) and not (args.project / "compose.yaml").is_file():
            raise ValueError("找不到 compose.yaml，请指定 --project")
        if cfg["forwarded_seeds"]:
            add_forwarded(args.project, cfg)
        filtered = set()
        rows, failures = crawl(cfg, state, filtered=filtered)
        for url in filtered:
            rows.pop(url, None)
        print(f"队列 {len(state.get('channels', {}))} 个频道，获取 {len(rows)} 条，"
              f"失败 {failures} 次", file=sys.stderr)
        if not args.apply:
            print(json.dumps(list(rows.values()), indent=2, ensure_ascii=False))
        else:
            if time.time() < state.get("retry_after", 0):
                previous = json.loads(path.read_text()) if path.exists() else {}
                save(path, {**previous, "retry_after": state["retry_after"]})
            if rows:
                save(base / "latest.json", list(rows.values()))
            if rows or filtered:
                apply(args.project, rows, state, filtered)
            save(path, state)
        return int(failures > 0 and not rows)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except (ValueError, TypeError, KeyError, OSError, subprocess.SubprocessError) as exc:
        if isinstance(exc, subprocess.CalledProcessError):
            print((exc.stderr or "")[-500:], file=sys.stderr)
        sys.exit(f"采集未完成，检查配置、锁和服务状态。{exc}")
