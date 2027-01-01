-- To find the workers whose report a run was given.
CREATE INDEX workflows_report ON workflows(report_run) WHERE report_run IS NOT NULL;
