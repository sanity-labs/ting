-- Never evict a nonce while its assertion could still be admitted. A full
-- window rejects new calls; a persistent time floor fences clock rollback.
CREATE TABLE IF NOT EXISTS peer_nonces(
 peer BLOB NOT NULL CHECK(length(peer)=32), nonce BLOB NOT NULL CHECK(length(nonce)=32),
 until_ms INTEGER NOT NULL, PRIMARY KEY(peer,nonce)
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS peer_nonces_expire ON peer_nonces(until_ms);
CREATE TABLE IF NOT EXISTS peer_clock(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), floor_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS peer_link_sender ON peer_links(peer);
