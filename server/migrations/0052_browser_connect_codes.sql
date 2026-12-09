-- "URL + code": the owner shows a code in Supermux and the extension claims it.
-- The pairing row remembers which chat showed the code (feedback goes there)
-- and who created it (the owner). Additive only.
ALTER TABLE browser_feedback_pairings ADD COLUMN session TEXT;
ALTER TABLE browser_feedback_pairings ADD COLUMN paired_by_user_id INTEGER;
ALTER TABLE browser_feedback_pairings ADD COLUMN paired_by_company_id INTEGER;
