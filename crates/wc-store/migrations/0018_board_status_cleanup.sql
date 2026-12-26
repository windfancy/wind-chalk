-- 0018_board_status_cleanup：移除任务白板「待验收 / 驳回」状态（0.4.0 已移除 judge/评估节点）
-- 历史任务映射：review（待验收）→ done（执行完成）；rejected（驳回）→ failed（失败）
UPDATE board_tasks SET status = 'done' WHERE status = 'review';
UPDATE board_tasks SET status = 'failed' WHERE status = 'rejected';
