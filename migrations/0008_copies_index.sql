-- For the check whether a message has a better copy in another folder, as
-- each message in a Gmail inbox has in All Mail. With the folder in the
-- index, the check reads no table row of the copy.
CREATE INDEX idx_messages_copies ON messages(account_id, message_id_header, folder_id);

-- The start of the new index.
DROP INDEX idx_messages_msgid;
