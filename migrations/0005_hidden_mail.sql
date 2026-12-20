-- A rule can hide mail from agents by the people or the subject of it. For
-- 'send', the addresses are the recipients. For 'read', they are everybody
-- that a message names: sender and recipients.
ALTER TABLE rules RENAME COLUMN recipients TO addresses;
ALTER TABLE rules ADD COLUMN subject TEXT;  -- a part of the subject, for 'read' only
