#!/usr/bin/env python3
"""Read joined broadcast channels with a dedicated Telegram user session."""
import argparse
import asyncio
import fcntl
import getpass
import json
import logging
import os
import re
import sqlite3
import subprocess
import sys
import time
from collections import deque
from contextlib import closing
from pathlib import Path

from telethon import TelegramClient, errors, events, functions, types

import collect

PAGE = 100
REFRESH = 900
PROJECT = collect.ROOT.parent.parent
STATE = Path("/var/lib/tg-search-userbot")
FLOODS = (errors.FloodWaitError, errors.FloodPremiumWaitError)


def scope(channel, config):
    """None means excluded, an empty username means local storage only."""
    if (not isinstance(channel, types.Channel) or not channel.broadcast
            or channel.megagroup or channel.left or channel.noforwards
            or channel.restricted or channel.min or collect.gambling(channel.title, channel.username)
            or (config.get("only_ids") and channel.id not in config["only_ids"])):
        return None
    if not channel.username:
        return "" if config["archive_private"] else None
    try:
        return collect.username(channel.username)
    except ValueError:
        return None


def post(channel, message, filtered=None):
    if (not isinstance(message, types.Message) or not message.post
            or message.peer_id != types.PeerChannel(channel.id)
            or message.noforwards or message.restriction_reason or message.ttl_period
            or getattr(message.media, "ttl_seconds", None)
            or isinstance(message.media, types.MessageMediaPaidMedia)):
        return None
    body = message.message or ""
    media = message.media
    kind = "其他"
    metadata = ""
    duration = 0
    if isinstance(media, types.MessageMediaDocument):
        file = message.file
        if message.video or message.video_note or message.gif or media.video or media.round:
            kind = "视频"
        elif message.audio or message.voice or media.voice:
            kind = "音乐"
        else:
            kind = "文件"
        if file:
            metadata = " ".join(x for x in (file.name, file.title, file.performer) if x)
            duration = max(0, int(file.duration or 0))
    elif isinstance(media, types.MessageMediaPhoto):
        kind = "图片"
    elif isinstance(media, types.MessageMediaPoll):
        metadata = " ".join([media.poll.question.text, *(a.text.text for a in media.poll.answers)])
    if not (collect.clean(body) or metadata or media):
        return None
    links = [getattr(entity, "url", None) for entity in message.entities or []]
    for row in getattr(message.reply_markup, "rows", []):
        for button in row.buttons:
            links.extend([getattr(button, "url", None), getattr(button, "text", None)])
    if collect.gambling(channel.username, channel.title, body, metadata, *links):
        if filtered is not None:
            filtered.add(message.id)
        return None
    return dict(kind=kind, body=body, metadata=metadata, duration=duration,
                date=int(message.date.timestamp()), album=message.grouped_id)


def resource(channel, name, mid, item):
    base = "https://t.me/" + name
    source = collect.clean(channel.title) or name
    if not mid:
        return dict(url=base, kind="频道", title=source[:100].strip(), description="@" + name)
    title = (collect.clean(item["body"].split("\n", 1)[0])
             or collect.clean(item["metadata"]) or item["kind"])
    if item["duration"] and item["kind"] == "视频":
        minutes, seconds = divmod(item["duration"], 60)
        title = f"[{minutes:02d}:{seconds:02d}] {title}"
    description = collect.clean(f'{source} · {item["metadata"]} {item["body"]}')
    return dict(url=f"{base}/{mid}", kind=item["kind"], title=title[:100].strip(),
                description=description[:1000])


def archive(path):
    db = sqlite3.connect(path)
    db.executescript("""
        CREATE TABLE IF NOT EXISTS progress(
            cid INTEGER, name TEXT, high INTEGER, before_id INTEGER,
            PRIMARY KEY(cid,name));
        CREATE TABLE IF NOT EXISTS posts(
            cid INTEGER, name TEXT, mid INTEGER, data TEXT, signature TEXT,
            PRIMARY KEY(cid,name,mid));
        CREATE TABLE IF NOT EXISTS pending(
            seq INTEGER PRIMARY KEY AUTOINCREMENT, cid INTEGER, name TEXT,
            mid INTEGER, UNIQUE(cid,name,mid));
    """)
    return db


async def store_page(db, channel, name, messages, progress=None, pending_seq=None):
    # A new public username never reuses a private archive or its checkpoints.
    key = (channel.id, name)
    items = {0: {"title": channel.title}}
    rejected = set()
    for message in messages:
        item = post(channel, message, rejected)
        if item:
            items[message.id] = item
    signatures = {}
    urls = {}
    if name:
        base = f"https://t.me/{name}"
        rows = {}
        filtered = set()
        for mid in items.keys() | rejected:
            url = f"{base}/{mid}" if mid else base
            urls[mid] = url
            if mid in rejected:
                filtered.add(url)
            else:
                rows[url] = resource(channel, name, mid, items[mid])
            previous = db.execute("SELECT signature FROM posts WHERE cid=? AND name=? AND mid=?",
                                  (*key, mid)).fetchone()
            if previous and previous[0]:
                signatures[url] = previous[0]
        state = {"hashes": signatures}
        await asyncio.to_thread(collect.apply, PROJECT, rows, state, filtered)
        signatures = state["hashes"]
    # Only advance after the Rust import succeeded. Event IDs cannot move the history cursor.
    with db:
        db.executemany("INSERT OR REPLACE INTO posts VALUES (?,?,?,?,?)", [
            (*key, mid, json.dumps(item, ensure_ascii=False), signatures.get(urls.get(mid)))
            for mid, item in items.items()])
        if progress is not None:
            db.execute("INSERT OR REPLACE INTO progress VALUES (?,?,?,?)", (*key, *progress))
        if pending_seq is not None:
            db.execute("DELETE FROM pending WHERE cid=? AND name=? AND seq<=?", (*key, pending_seq))


async def joined(client, config):
    dialogs = client.iter_dialogs()
    dialogs.wait_time = config["delay"]
    result = {}
    async for dialog in dialogs:
        channel = dialog.entity
        name = scope(channel, config)
        if name is not None:
            result[channel.id] = (channel, name, dialog.dialog.top_message)
    return result


class Worker:
    def __init__(self, client, db, config):
        self.client, self.db, self.config = client, db, config
        self.channels = {}
        self.queue = deque()
        self.signal = asyncio.Event()

    async def notify(self, event):
        # Only enqueue IDs. Fetch again to verify current visibility and batch edits.
        peer = event.message.peer_id
        if not isinstance(peer, types.PeerChannel) or peer.channel_id not in self.channels:
            return
        _, name, _ = self.channels[peer.channel_id]
        with self.db:
            self.db.execute("INSERT OR REPLACE INTO pending(cid,name,mid) VALUES(?,?,?)",
                            (peer.channel_id, name, event.message.id))
        self.signal.set()

    def cursor(self, cid, name):
        return self.db.execute("SELECT high,before_id FROM progress WHERE cid=? AND name=?",
                               (cid, name)).fetchone()

    async def refresh(self):
        self.channels = await joined(self.client, self.config)
        # Keep the previous rotation order even if a complete round takes over 15 minutes.
        todo = set()
        for cid, (_, name, top) in self.channels.items():
            cursor = self.cursor(cid, name)
            if not cursor or cursor[1]:
                todo.add((cid, "history"))
            if cursor and top > cursor[0]:
                todo.add((cid, "new"))
        self.queue = deque(job for job in self.queue if job in todo)
        self.queue.extend(sorted(todo.difference(self.queue)))
        print(f"已加入且符合条件的频道 {len(self.channels)} 个，待补录任务 {len(self.queue)} 个")

    def live_batch(self):
        for cid, name in self.db.execute("SELECT cid,name FROM pending ORDER BY seq"):
            if cid in self.channels and self.channels[cid][1] == name:
                pending = self.db.execute(
                    "SELECT mid,seq FROM pending WHERE cid=? AND name=? ORDER BY seq LIMIT ?",
                    (cid, name, PAGE)).fetchall()
                return cid, pending
        return None

    async def page(self, cid, mode, pending=None):
        channel, name, top = self.channels[cid]
        cursor = self.cursor(cid, name)
        high, before = cursor or (0, 0)
        newer = mode == "new"
        if pending:
            request = functions.channels.GetMessagesRequest(
                channel, [types.InputMessageID(mid) for mid, _ in pending])
        else:
            # Telethon reverse history pagination: start just above the last confirmed ID.
            request = functions.messages.GetHistoryRequest(
                channel, high + 1 if newer else before, None, -PAGE if newer else 0,
                PAGE, 0, 0, 0)
        try:
            result = await self.client(request)
        except errors.MessageIdsEmptyError:
            if not pending:
                raise
            # All event IDs have disappeared. Do not discard later notifications.
            with self.db:
                self.db.execute("DELETE FROM pending WHERE cid=? AND name=? AND seq<=?",
                                (cid, name, pending[-1][1]))
            return False
        current = next((c for c in result.chats if isinstance(c, (types.Channel, types.ChannelForbidden))
                        and c.id == cid), None)
        if not current or getattr(current, "min", False):
            # Empty pages can omit the channel. Never assume it is still public.
            await asyncio.sleep(self.config["delay"])
            current = await self.client.get_entity(channel)
        if scope(current, self.config) != name or current.id != cid:
            # Fail closed on a private/protected/renamed source or missing metadata.
            self.channels.pop(cid)
            print(f"频道 {cid} 状态变化或无法核实，暂停至下轮")
            return False
        messages = [m for m in result.messages if m.id > 0 and
                    (isinstance(m, types.MessageEmpty) or m.peer_id == types.PeerChannel(cid))]
        if pending:
            await store_page(self.db, current, name, messages, pending_seq=pending[-1][1])
            return False
        if newer:
            messages = [m for m in messages if m.id > high]
            if not messages:
                return False
            high = max(m.id for m in messages)
            more = high < top
        else:
            if before:
                messages = [m for m in messages if m.id < before]
            if not cursor and messages:
                high = max(m.id for m in messages)
            before = min((m.id for m in messages), default=0)
            if before == 1:
                before = 0
            more = bool(before)
        await store_page(self.db, current, name, messages, (high, before))
        print(f"频道 {cid} 本批读取 {len(messages)} 条，最新进度 {high}，历史边界 {before}")
        return more

    async def run(self, once):
        if not once:
            self.client.add_event_handler(self.notify, events.NewMessage())
            self.client.add_event_handler(self.notify, events.MessageEdited())
        refresh_at = 0
        live_turn = True
        while self.client.is_connected():
            if time.monotonic() >= refresh_at:
                await self.refresh()
                refresh_at = float("inf") if once else time.monotonic() + REFRESH
                await asyncio.sleep(self.config["delay"])
            batch = self.live_batch() if live_turn or not self.queue else None
            if batch:
                cid, pending = batch
                mode = "live"
            elif self.queue:
                cid, mode = self.queue.popleft()
                pending = None
                if cid not in self.channels:
                    continue
            elif once:
                return
            else:
                self.signal.clear()
                try:
                    await asyncio.wait_for(self.signal.wait(), timeout=30)
                except asyncio.TimeoutError:
                    pass
                continue
            live_turn = not bool(batch)
            try:
                if await self.page(cid, mode, pending):
                    self.queue.append((cid, mode))
            except FLOODS:
                raise
            except errors.RPCError as exc:
                if once:
                    raise
                self.channels.pop(cid)
                print(f"频道 {cid} 请求失败 {type(exc).__name__}，下轮重试")
            await asyncio.sleep(self.config["delay"])
        raise ConnectionError("Telegram disconnected")


def configuration(path, login):
    if login and not path.exists():
        api_id = input("API ID: ").strip()
        api_hash = getpass.getpass("API Hash（隐藏输入）: ").strip()
        if (not re.fullmatch("[0-9]{1,10}", api_id) or not 0 < int(api_id) < 2**31
                or not re.fullmatch("[a-fA-F0-9]{32}", api_hash)):
            raise ValueError("API ID 或 Hash 格式错误")
        collect.save(path, dict(api_id=int(api_id), api_hash=api_hash,
                                archive_private=True, delay=5))
    if not path.is_file():
        raise ValueError("请先执行 login")
    cfg = json.loads(path.read_text(encoding="utf8"))
    if (not isinstance(cfg, dict)
            or set(cfg) - {"only_ids"} != {"api_id", "api_hash", "archive_private", "delay"}
            or type(cfg["api_id"]) is not int or not 0 < cfg["api_id"] < 2**31
            or not re.fullmatch("[a-fA-F0-9]{32}", cfg["api_hash"])
            or type(cfg["archive_private"]) is not bool or not isinstance(cfg.get("only_ids", []), list)
            or any(type(i) is not int or i <= 0 for i in cfg.get("only_ids", []))
            or type(cfg["delay"]) is not int or not 3 <= cfg["delay"] <= 60):
        raise ValueError("请检查 API 凭据和采集配置格式")
    return cfg


async def execute(command, root):
    login = command in ("login", "all")
    cfg = configuration(root / "config.json", login)
    if login:
        if command != "all" and cfg.get("only_ids"):
            print("保留旧版指定的频道范围。要切换为全部频道，请执行 userbot.sh all。")
        else:
            print("将自动同步账号已加入和以后加入的全部符合条件的广播频道。")
        print("公开频道进入搜索库，私密频道" +
              ("只归档到本机。" if command == "all" or cfg["archive_private"] else "跳过。"))
    cooldown = root / "cooldown.json"
    if cooldown.exists():
        remaining = json.loads(cooldown.read_text()) - time.time()
        if remaining > 0:
            print(f"Telegram 限流冷却还剩 {int(remaining)+1} 秒")
            await asyncio.sleep(remaining)
    client = TelegramClient(str(root / "account"), cfg["api_id"], cfg["api_hash"],
                            flood_sleep_threshold=0, receive_updates=command == "run")
    try:
        if login:
            await client.start(phone=lambda: input("小号手机号（含国家码）: "),
                               code_callback=lambda: getpass.getpass("验证码: "))
        else:
            await client.connect()
        me = await client.get_me()
        if not me or me.bot:
            raise ValueError("请先使用 Telegram 用户账号执行 login")
        owner = root / "owner.json"
        if owner.exists() and json.loads(owner.read_text()) != me.id:
            raise ValueError("账号与本地状态不一致，请使用独立目录")
        if login:
            collect.save(owner, me.id)
            # Widen an existing installation only after an explicit request and owner check.
            if command == "all":
                cfg.pop("only_ids", None)
                cfg["archive_private"] = True
                collect.save(root / "config.json", cfg)
            print("登录成功，已保存会话。")
            return
        if not owner.exists():
            raise ValueError("请先执行 login")
        if command == "list":
            for cid, (channel, name, _) in (await joined(client, cfg)).items():
                print(cid, "@" + name if name else "仅本地", collect.clean(channel.title))
            return
        with closing(archive(root / "archive.db")) as db:
            await Worker(client, db, cfg).run(command == "once")
    except FLOODS as exc:
        wait = max(1, exc.seconds) + 1
        collect.save(cooldown, time.time() + wait)
        print(f"Telegram 限流，至少等待 {wait} 秒后重试")
        raise
    finally:
        await client.disconnect()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["login", "all", "list", "once", "run"])
    parser.add_argument("--state", type=Path, default=STATE)
    args = parser.parse_args()
    os.umask(0o077)
    args.state.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.state.stat().st_mode & 0o077:
        raise ValueError("请将状态目录权限设为 700")
    with (args.state / "worker.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        asyncio.run(execute(args.command, args.state))


if __name__ == "__main__":
    logging.getLogger("telethon").setLevel(logging.CRITICAL)
    try:
        main()
    except KeyboardInterrupt:
        pass
    except BlockingIOError:
        sys.exit("请先停止正在使用该会话的采集进程")
    except (OSError, ValueError, TypeError, sqlite3.Error, subprocess.SubprocessError,
            errors.RPCError) as exc:
        # Keep credentials, raw Telegram messages and database output out of journald.
        sys.exit(f"采集停止 {type(exc).__name__}" + (f" {exc}" if type(exc) is ValueError else ""))
