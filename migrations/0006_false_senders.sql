-- Why a new sender can be somebody else than it seems.
ALTER TABLE senders ADD COLUMN warning TEXT;
-- The names that each known address used.
CREATE INDEX idx_messages_sender ON messages(from_addr COLLATE NOCASE, from_name);
