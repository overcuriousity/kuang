-- The runs that last gave a task its content and its prompt. A judge that is asked about it later has to see what they had
-- read, and not what the run had read that has added it. Nothing if no run did, or if nobody knows.
ALTER TABLE tasks ADD COLUMN content_run INTEGER REFERENCES runs(id);
ALTER TABLE tasks ADD COLUMN prompt_run INTEGER REFERENCES runs(id);
-- One from before has a text from the call that has added it only if that is there word by word. No change was noted.
UPDATE tasks SET
  content_run = (SELECT t.asked_run FROM tasks t JOIN messages m ON m.id = t.asked_message, json_each(m.tool_calls) c
                 WHERE t.id = tasks.id AND c.value ->> 'id' = t.asked_call AND trim(t.content) = trim(
                   CASE WHEN json_valid(c.value ->> 'arguments') THEN (c.value ->> 'arguments') ->> 'content' END) LIMIT 1),
  prompt_run = (SELECT t.asked_run FROM tasks t JOIN messages m ON m.id = t.asked_message, json_each(m.tool_calls) c
                WHERE t.id = tasks.id AND c.value ->> 'id' = t.asked_call AND trim(t.prompt) = trim(
                  CASE WHEN json_valid(c.value ->> 'arguments') THEN (c.value ->> 'arguments') ->> 'ai_prompt' END) LIMIT 1)
  WHERE asked_run IS NOT NULL;

-- How often a judge was asked and gave nothing that can be used. After the third time nobody is asked again.
ALTER TABLE unanswered ADD COLUMN tries INTEGER NOT NULL DEFAULT 1;
