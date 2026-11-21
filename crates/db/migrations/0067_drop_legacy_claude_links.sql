-- Workspace machines no longer probe Claude themselves: requests leave through
-- the account's bound AMA. Readings stored by older versions ("直连",
-- "经代理 <host>:<port>", ...) describe a path that is no longer used and were
-- only replaced when a session happened to run on that machine again.
UPDATE nodes
SET capabilities = json_remove(capabilities, '$.claude_link')
WHERE name NOT IN ('ama-0', 'ama-1')
  AND json_valid(capabilities)
  AND json_type(capabilities, '$.claude_link') IS NOT NULL
  AND COALESCE(json_extract(capabilities, '$.claude_link.route'), '') <> '使用账号绑定的 AMA 出口';
