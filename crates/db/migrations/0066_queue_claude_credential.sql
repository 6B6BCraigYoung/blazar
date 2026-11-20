-- A queued subscription prompt belongs to the account revision authorized at enqueue.
-- Older entries have no such evidence and require confirmation before native delivery.
ALTER TABLE queued_messages ADD COLUMN claude_credential_tag TEXT;
-- A fresh automatic request may use the notebook's then-current subscription candidates.
ALTER TABLE queued_messages ADD COLUMN claude_auto_credentials TEXT;
