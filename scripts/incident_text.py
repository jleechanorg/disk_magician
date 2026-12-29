#!/usr/bin/python3
"""Disk incident JSONL to the explicitly enrolled Mac owner's Messages thread."""
import fcntl
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time


def send(request):
    home = Path.home()
    if (home / ".disk-usage-alert.silenced").exists():
        return {"status": "pending", "reason": "muted_by_user"}
    if request["destination"] != "text" or request["severity"] not in ("90", "recovery"):
        raise ValueError("unexpected text route")
    # A numeric chat row alone is insufficient after Messages database migration.
    state = Path(__file__).resolve().parent
    chat = int((state / "text-chat-id").read_text())
    db = sqlite3.connect((home / "Library/Messages/chat.db").as_uri() + "?mode=ro", uri=True)
    owner = db.execute("""
        SELECT 1 FROM chat c WHERE c.ROWID=? AND c.service_name='iMessage'
        AND c.chat_identifier LIKE '+%' AND
        (SELECT count(*) FROM chat_handle_join WHERE chat_id=c.ROWID)=1 AND
        EXISTS (SELECT 1 FROM message WHERE is_from_me=1 AND destination_caller_id=c.chat_identifier)
    """, (chat,)).fetchone()
    if not owner:
        raise ValueError("no verified self conversation")
    tag = hashlib.sha256(request["idempotency_key"].encode()).hexdigest()[:24]
    marker = f"[diskm {tag}]"
    with (state / "text-delivery.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        for attempt in range(31):
            row = db.execute("""
                SELECT m.guid, m.is_delivered, m.is_read
                FROM message m JOIN chat_message_join j ON j.message_id=m.ROWID
                WHERE j.chat_id=? AND m.is_from_me=1 AND (instr(m.text,?)>0 OR instr(m.attributedBody,?)>0)
                ORDER BY m.ROWID DESC LIMIT 1
            """, (chat, marker, marker.encode())).fetchone()
            if row and (row[1] or row[2]):
                return {"status": "delivered", "delivery_id": row[0]}
            if attempt == 0 and not row:
                subprocess.run(["/opt/homebrew/bin/imsg", "send", "--chat-id", str(chat),
                                "--service", "imessage", "--text", request["message"]+" "+marker],
                               check=True, capture_output=True, timeout=25)
            time.sleep(0.5)
    return {"status": "pending", "reason": "awaiting_messages_confirmation"}


if __name__ == "__main__":
    print(json.dumps(send(json.load(sys.stdin))))
