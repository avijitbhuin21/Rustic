-- All-projects agent ("Rustic-Agent" hub). A task or CLI session spawned by a
-- hub task records that hub task here so the child can link back to it and
-- the hub can find its children again after a restart. NULL for everything a
-- user started. No FK: the hub row may be deleted while its children live on.

ALTER TABLE tasks ADD COLUMN origin_task_id TEXT;
ALTER TABLE external_agent_sessions ADD COLUMN origin_task_id TEXT;

CREATE INDEX IF NOT EXISTS idx_tasks_origin ON tasks(origin_task_id)
    WHERE origin_task_id IS NOT NULL;
