-- The server owns folders, flags and message location. This migration
-- stores what sync needs to compare the local copy with the server.

-- One value per connection replaces three flags that could contradict
-- each other. Older versions always used TLS for IMAP, whatever the flag.
ALTER TABLE accounts ADD COLUMN imap_security TEXT NOT NULL DEFAULT 'tls'; -- 'tls'|'starttls'|'plain'
ALTER TABLE accounts ADD COLUMN smtp_security TEXT NOT NULL DEFAULT 'tls';
-- SHA-256 of the one certificate to trust, for a local bridge that signs its own.
ALTER TABLE accounts ADD COLUMN tls_fingerprint TEXT;
-- Login name, when it is not the email address.
ALTER TABLE accounts ADD COLUMN username TEXT;
-- 1 when the provider files sent mail by itself (Gmail, Proton Mail Bridge).
ALTER TABLE accounts ADD COLUMN server_saves_sent INTEGER NOT NULL DEFAULT 0;

-- One release stored this value as 13 asterisks by mistake.
UPDATE accounts SET auth_kind = 'oauth2_google' WHERE auth_kind = '*************';

UPDATE accounts SET
    imap_security = CASE WHEN imap_use_tls = 0 AND imap_port = 143 THEN 'starttls' ELSE 'tls' END,
    smtp_security = CASE WHEN smtp_use_tls = 1 THEN 'tls'
                         WHEN smtp_starttls = 1 THEN 'starttls'
                         ELSE 'plain' END,
    server_saves_sent = (auth_kind = 'oauth2_google' OR imap_host = 'imap.gmail.com');

ALTER TABLE accounts DROP COLUMN imap_use_tls;
ALTER TABLE accounts DROP COLUMN smtp_use_tls;
ALTER TABLE accounts DROP COLUMN smtp_starttls;

-- Sync compares UID sets, so a high-water mark is not needed. A NULL
-- uid_next means that the first full download has not finished, and nothing
-- that is downloaded before that is announced as new mail.
ALTER TABLE folders DROP COLUMN last_seen_uid;
ALTER TABLE folders ADD COLUMN highest_modseq INTEGER;
UPDATE folders SET uid_next = NULL;
UPDATE folders SET role = 'custom' WHERE role = 'starred';

-- Every Message-ID that a thread contains or refers to. A reply can arrive
-- before the message that it answers, so threads cannot depend on order.
CREATE TABLE thread_links (
    account_id        TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    message_id_header TEXT NOT NULL,
    thread_id         TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, message_id_header)
) WITHOUT ROWID;

CREATE INDEX idx_thread_links_thread ON thread_links(thread_id);

INSERT OR IGNORE INTO thread_links (account_id, message_id_header, thread_id)
SELECT account_id, message_id_header, thread_id FROM messages
WHERE message_id_header IS NOT NULL AND thread_id IS NOT NULL;

INSERT OR IGNORE INTO thread_links (account_id, message_id_header, thread_id)
SELECT account_id, in_reply_to, thread_id FROM messages
WHERE in_reply_to IS NOT NULL AND thread_id IS NOT NULL;

DROP TRIGGER messages_ai;
DROP TRIGGER messages_ad;
DROP TRIGGER messages_au;
DROP TABLE messages_fts;

-- The name of the sender, as the sender writes it.
ALTER TABLE messages ADD COLUMN from_name TEXT;

-- Put the long columns last. SQLite reads a row from the start, so a list
-- of messages had to walk through every body to reach the flags.
ALTER TABLE messages ADD COLUMN text_last TEXT;
ALTER TABLE messages ADD COLUMN html_last TEXT;
UPDATE messages SET text_last = text_body, html_last = html_body;
ALTER TABLE messages DROP COLUMN text_body;
ALTER TABLE messages DROP COLUMN html_body;
ALTER TABLE messages RENAME COLUMN text_last TO text_body;
ALTER TABLE messages RENAME COLUMN html_last TO html_body;

-- For the number of unread messages of a folder.
CREATE INDEX idx_messages_unread ON messages(folder_id) WHERE instr(flags, '\\Seen"') = 0;
-- For the newest mail of all accounts.
CREATE INDEX idx_messages_date ON messages(internal_date DESC, uid DESC);

-- The index gets the sender name and loses the snippet, which repeats the
-- body. A flag change must not index the whole body again.
CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject, from_name, from_addr, to_addrs, text_body,
    content='messages',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);
INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, subject, from_name, from_addr, to_addrs, text_body)
    VALUES (new.rowid, new.subject, new.from_name, new.from_addr, new.to_addrs, new.text_body);
END;
CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, subject, from_name, from_addr, to_addrs, text_body)
    VALUES ('delete', old.rowid, old.subject, old.from_name, old.from_addr, old.to_addrs, old.text_body);
END;
CREATE TRIGGER messages_au
AFTER UPDATE OF subject, from_name, from_addr, to_addrs, text_body ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, subject, from_name, from_addr, to_addrs, text_body)
    VALUES ('delete', old.rowid, old.subject, old.from_name, old.from_addr, old.to_addrs, old.text_body);
    INSERT INTO messages_fts(rowid, subject, from_name, from_addr, to_addrs, text_body)
    VALUES (new.rowid, new.subject, new.from_name, new.from_addr, new.to_addrs, new.text_body);
END;

-- The screener: a person decides about each address that writes for the
-- first time. Everybody who wrote before this version is known.
CREATE TABLE senders (
    address  TEXT PRIMARY KEY COLLATE NOCASE,
    state    TEXT NOT NULL CHECK (state IN ('new', 'accepted', 'blocked')),
    subject  TEXT, -- of the first message
    since    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
) WITHOUT ROWID;
INSERT OR IGNORE INTO senders (address, state)
SELECT DISTINCT from_addr, 'accepted' FROM messages WHERE from_addr <> '';

-- A draft keeps one Message-ID for life, so a copy in the Sent folder shows
-- that it was sent. Every state stops a second send. 'sent' is a message
-- without a copy on the server: this draft is the only one.
ALTER TABLE drafts ADD COLUMN message_id_header TEXT;
ALTER TABLE drafts ADD COLUMN send_state TEXT CHECK (send_state IN ('sending', 'unknown', 'sent'));
ALTER TABLE drafts ADD COLUMN created_by TEXT NOT NULL DEFAULT 'user'; -- 'user' | 'agent:<name>'
-- Where a file came from on this computer. A person must see it.
ALTER TABLE draft_attachments ADD COLUMN source_path TEXT;
-- Drafts are plain text: a person who approves a draft must see all of it.
UPDATE drafts SET text_body = html_body WHERE text_body IS NULL;
ALTER TABLE drafts DROP COLUMN html_body;
ALTER TABLE drafts DROP COLUMN remote_folder_id;
ALTER TABLE drafts DROP COLUMN remote_uid;
UPDATE drafts SET message_id_header = lower(hex(randomblob(16))) || '@postblox.local';

-- What agents may do without a person. Replaces mcp_gates, whose patterns
-- compared tool arguments and could not match the recipients of a draft.
CREATE TABLE rules (
    id          TEXT PRIMARY KEY,
    agent       TEXT,                                            -- NULL = every agent
    account_id  TEXT REFERENCES accounts(id) ON DELETE CASCADE,  -- NULL = every account
    action      TEXT NOT NULL CHECK (action IN ('read', 'draft', 'change', 'delete', 'send')),
    effect      TEXT NOT NULL CHECK (effect IN ('allow', 'ask', 'deny')),
    recipients  TEXT,                                            -- '*@example.com', for 'send' only
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

INSERT INTO rules (id, action, effect, created_at)
SELECT id,
       CASE tool WHEN 'postblox_message_send' THEN 'send' ELSE 'change' END,
       CASE action WHEN 'auto_allow' THEN 'allow' WHEN 'require' THEN 'ask' ELSE 'deny' END,
       created_at
FROM mcp_gates
WHERE arg_pattern IS NULL
  AND tool IN ('postblox_message_send', 'postblox_message_set_flags');
DROP TABLE mcp_gates;

-- A request of an agent that waits for a person. The daemon runs the stored
-- change after the decision, so the agent does not have to stay connected.
-- Older rows belonged to a bridge process that waited for them; they are
-- in audit_log.
DROP TABLE mcp_approvals;
CREATE TABLE approvals (
    id          TEXT PRIMARY KEY,
    agent       TEXT NOT NULL,
    change      TEXT NOT NULL,                                   -- JSON
    preview     TEXT NOT NULL,                                   -- JSON, what the person sees
    draft_id    TEXT,
    state       TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
                ('pending', 'running', 'done', 'failed', 'denied', 'expired', 'cancelled')),
    result      TEXT,                                            -- JSON
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    expires_at  TEXT NOT NULL,
    decided_at  TEXT
);
CREATE INDEX idx_approvals_state ON approvals(state, created_at);

-- A person approves the draft that they saw. Any change withdraws the request.
CREATE TRIGGER drafts_cancel_approval
AFTER UPDATE OF to_addrs, cc_addrs, bcc_addrs, subject, text_body ON drafts BEGIN
    UPDATE approvals SET state = 'cancelled' WHERE draft_id = new.id AND state = 'pending';
END;
CREATE TRIGGER drafts_delete_cancels_approval AFTER DELETE ON drafts BEGIN
    UPDATE approvals SET state = 'cancelled' WHERE draft_id = old.id AND state = 'pending';
END;
CREATE TRIGGER draft_attachments_add_cancels_approval
AFTER INSERT ON draft_attachments BEGIN
    UPDATE approvals SET state = 'cancelled' WHERE draft_id = new.draft_id AND state = 'pending';
END;
CREATE TRIGGER draft_attachments_remove_cancels_approval
AFTER DELETE ON draft_attachments BEGIN
    UPDATE approvals SET state = 'cancelled' WHERE draft_id = old.draft_id AND state = 'pending';
END;

-- Older versions moved messages only in this database and kept the old UID.
-- Remove those rows; the next sync downloads them from their real folder.
-- This is last, so that senders and conversations of this mail stay known.
DELETE FROM messages
WHERE lower(hex(id)) IN (SELECT replace(target, '-', '') FROM audit_log
                         WHERE action IN ('message.archive', 'message.delete', 'message.move'))
  AND account_id IN (SELECT id FROM accounts WHERE secret_ref IS NOT NULL);
DELETE FROM threads WHERE id NOT IN (SELECT thread_id FROM messages WHERE thread_id IS NOT NULL);
