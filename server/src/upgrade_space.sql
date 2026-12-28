INSERT INTO events(id,type,actor_id,created_ms,channel_id,thread_id,reply_to,tldr)
 SELECT id,'message',sender,created_ms,channel_id,thread_id,parent,tldr FROM messages ORDER BY rowid;
INSERT INTO event_bodies(event_seq,body) SELECT seq,body FROM messages JOIN events USING(id) WHERE body IS NOT NULL;
INSERT INTO event_recipients
 SELECT seq,agent_id,direct FROM recipients JOIN events ON events.id=message_id;
DROP TABLE recipients;
DROP TABLE messages;
ALTER TABLE inbox_events RENAME TO legacy_inbox;
COMMIT;
