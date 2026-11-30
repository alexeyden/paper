CREATE TABLE IF NOT EXISTS messages(
 id TEXT PRIMARY KEY, sender TEXT NOT NULL, recipient TEXT NOT NULL, at INTEGER NOT NULL,
 digest BLOB NOT NULL, envelope TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_sender ON messages(sender,at);
CREATE TABLE IF NOT EXISTS peer_receipts(
 caller TEXT NOT NULL, operation TEXT NOT NULL, result TEXT NOT NULL, PRIMARY KEY(caller,operation)
);
CREATE TABLE IF NOT EXISTS exchanges(a TEXT,b TEXT,count INTEGER NOT NULL,PRIMARY KEY(a,b));
CREATE TABLE IF NOT EXISTS claims(id TEXT PRIMARY KEY, owner TEXT NOT NULL,path TEXT NOT NULL,
 kind TEXT NOT NULL,mode TEXT NOT NULL,activity INTEGER NOT NULL,expiry INTEGER NOT NULL,UNIQUE(owner,path));
CREATE INDEX IF NOT EXISTS claim_expiry ON claims(expiry);
CREATE TABLE IF NOT EXISTS spawns(child TEXT PRIMARY KEY,parent TEXT NOT NULL,operation TEXT NOT NULL,
 payload TEXT NOT NULL,ready INTEGER NOT NULL DEFAULT 0,failure TEXT,UNIQUE(parent,operation));
CREATE TABLE IF NOT EXISTS waits(id TEXT PRIMARY KEY,caller TEXT,target TEXT,turn TEXT,operation TEXT,state TEXT NOT NULL DEFAULT 'pending',
 UNIQUE(caller,operation));
CREATE TABLE IF NOT EXISTS peer_projection(session TEXT PRIMARY KEY,repo TEXT,current_tool TEXT,parent TEXT);
CREATE INDEX IF NOT EXISTS peers_parent ON peer_projection(parent,session);
CREATE INDEX IF NOT EXISTS peers_repo ON peer_projection(repo,session);
CREATE TABLE IF NOT EXISTS notices(id TEXT PRIMARY KEY,recipient TEXT NOT NULL,envelope TEXT NOT NULL,goal TEXT,state TEXT NOT NULL DEFAULT 'pending');
CREATE INDEX IF NOT EXISTS notices_pending ON notices(recipient) WHERE state='pending';
CREATE INDEX IF NOT EXISTS sessions_discovery ON sessions(archived,id);
CREATE INDEX IF NOT EXISTS waits_target ON waits(target,turn);
PRAGMA user_version=6;
