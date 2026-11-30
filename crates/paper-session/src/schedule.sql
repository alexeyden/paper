CREATE TABLE schedules (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    due INTEGER NOT NULL,
    goal_id TEXT,
    payload TEXT NOT NULL
);
CREATE INDEX schedules_due ON schedules(due, id);
CREATE INDEX schedules_owner ON schedules(session_id);
CREATE UNIQUE INDEX schedules_goal ON schedules(session_id, goal_id) WHERE goal_id IS NOT NULL;
CREATE TABLE pending_inputs (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL,
    schedule_id TEXT,
    intended_at INTEGER NOT NULL,
    goal_id TEXT,
    payload TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'queued',
    turn_id TEXT,
    UNIQUE(schedule_id, intended_at)
);
CREATE INDEX inputs_owner ON pending_inputs(session_id, position) WHERE state='queued';
CREATE INDEX inputs_queue ON pending_inputs(position) WHERE state='queued';
CREATE TABLE schedule_operations (
    session_id TEXT NOT NULL,
    start_seq INTEGER NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY(session_id, start_seq)
);
ALTER TABLE sessions ADD COLUMN waiting_ready_at INTEGER;
CREATE INDEX sessions_ready_wait ON sessions(waiting_ready_at, id) WHERE waiting_ready_at IS NOT NULL;
PRAGMA user_version = 4;
