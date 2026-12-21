-- For the page of conversations of a folder. The list groups the mail of the
-- folder by ifnull(thread_id, id) and takes the newest date of each. With
-- these columns in the index, it reads the index only, not each row with its
-- body. The columns are plain: SQLite reads the table row for an indexed
-- expression in a GROUP BY.
CREATE INDEX idx_messages_folder_conversation
    ON messages(folder_id, internal_date DESC, thread_id, id);

-- The start of the new index.
DROP INDEX idx_messages_folder_date;
