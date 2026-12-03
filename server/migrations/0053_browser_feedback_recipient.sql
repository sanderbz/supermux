-- Feedback from an "All my agents" connection can go to a chat the owner picks
-- in the extension. NULL: the connection's own chat (every earlier row).
ALTER TABLE browser_feedback ADD COLUMN session TEXT;
