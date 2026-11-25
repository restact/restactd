-- A replay-floor tombstone is swept once no retained event at or under its path remains (ADR-0158 D4). The
-- lookup is a range on the topic in byte order. The index keys a bounded prefix, so a topic of any length fits
-- a btree row (the 2704-byte limit; 512 characters are at most 2048 bytes), and the query rechecks the full topic.
CREATE INDEX event_log_topic_c_seq ON event_log ((left(topic, 512) COLLATE "C"), seq);
