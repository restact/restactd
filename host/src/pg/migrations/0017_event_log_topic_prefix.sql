-- A replay-floor tombstone is swept once no retained event at or under its path remains (ADR-0158 D4). The
-- lookup is a range on the topic in byte order, which this index serves; the (topic_key, seq) index only
-- serves an exact topic.
CREATE INDEX event_log_topic_c_seq ON event_log ((topic COLLATE "C"), seq);
